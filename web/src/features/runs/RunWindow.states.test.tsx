// @vitest-environment jsdom
// Each state of a run as the daemon's own suite records it, painted: the words the daemon says of
// each thing stand in that thing's own row, and the box offers what the daemon offers.
//
// Reached by: `crates/testkit/data/run_thread.json`, `crates/engine/src/thread/`.

import { act, cleanup, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { shortRunId } from "../../lib/format";
import type { RunView, ThreadEntry, ThreadEntryBody } from "../../protocol/generated";
import { isReplaced, stepsOf } from "./plan/card";
import { saidByTheTitle } from "./plan/wordsOnScreen";
import { RECORDED_STATES, RecordedDaemon } from "./recordedRuns";
import { entryId } from "./rowIds";
import { Layout, offScreen, onScreen, passes, renderRunApp, settle } from "./runWindowApp";

/** The words of an entry of `run` that its row shows without being opened. */
function wordsOf(body: ThreadEntryBody, run: RunView): (string | null | undefined)[] {
  switch (body.kind) {
    case "request":
    case "message":
    case "fact":
      return [body.text];
    case "step":
      return [body.label, body.state.kind === "running" ? body.by : body.summary || body.by];
    case "plan":
      return [
        body.card.title,
        saidByTheTitle(body.card, run),
        ...(isReplaced(body.card) ? [] : body.card.blocks.map(({ heading }) => heading)),
        ...(isReplaced(body.card) ? [] : stepsOf(body.card.blocks).map(({ title }) => title.text)),
      ];
    case "checks":
      return [body.label, ...(body.over ? [] : body.failures.map(({ output }) => output))];
    case "changes":
      return body.files.map(({ path }) => path);
    case "outcome":
      // The pull request names the branch once there is one.
      return [body.headline, body.pull_request ? `#${body.pull_request.number}` : body.branch];
    case "followed_by":
      return [`Followed by ${shortRunId(body.run)}`];
    case "decision":
      // What an open one asks stands in the box.
      return body.state.kind === "answered"
        ? [body.state.text ? body.state.text : body.state.answer, body.state.by]
        : [];
  }
}

const words = (element: Element | null) => (element?.textContent ?? "").replace(/\s+/g, " ");

describe("a state the daemon records", () => {
  afterEach(() => {
    cleanup();
    offScreen();
  });

  it.each(RECORDED_STATES)("is painted in the daemon's words: $state", async (recorded) => {
    const { run, thread } = recorded;
    onScreen();
    new Layout();
    vi.setSystemTime(Math.max(...thread.entries.map(({ at }) => at)));
    const daemon = new RecordedDaemon(recorded);
    renderRunApp(daemon, `/runs/${run.id}`);
    await settle();
    daemon.chatIsRead();
    await settle();

    expect(words(document.querySelector("header"))).toContain(thread.outlook.text);
    for (const { id, body } of thread.entries) {
      const row = words(document.getElementById(entryId(id)));
      for (const says of wordsOf(body, run)) {
        if (says) expect(row, id).toContain(says.trim().replace(/\s+/g, " "));
      }
    }
    const [first] = thread.addressees;
    if (first) expect(screen.getByPlaceholderText(first.prompt)).toBeTruthy();
    // A run that goes on with nobody to read keeps its box, and nobody writes in it.
    else expect(document.querySelector("#run-message:not([readonly])")).toBeNull();
    // A whole commit is only noise in a conversation.
    expect(words(document.querySelector(".run-thread"))).not.toMatch(/[0-9a-f]{40}/);
    expect(words(document.body)).not.toMatch(/undefined|\bnull\b|NaN|\[object/);
  });

  it("tells what came of each note of the round before, and of the part it is about", async () => {
    const recorded = RECORDED_STATES.find(({ state }) => state === "plan_gate_round_2");
    if (!recorded?.decision) throw new Error("No second round is recorded");
    onScreen();
    new Layout();
    const daemon = new RecordedDaemon(recorded);
    renderRunApp(daemon, `/runs/${recorded.run.id}?place=round:${recorded.decision.id}`);
    await settle();
    daemon.chatIsRead();
    await settle();
    // What is read while the page is first painted lands on the next tick of a clock that a test
    // holds still.
    await passes(1);

    const [onAll, onAChoice] = [...document.querySelectorAll(".run-noted")].map(words);
    expect(words(document.querySelector(".run-side-body b"))).toBe("Ask for changes");
    // A whole decision does not change, and its note says by itself what came of it.
    expect(onAll).toMatch(/^the whole decision ?Add a proof/);
    expect(onAll).toContain("Followed: The first task now proves");
    expect(onAChoice).toContain("stands as it was");
  });

  it.each([
    ["in the box", true],
    ["in its row", false],
  ])("opens the first file a question warns of, from its words %s", async (_, mayAnswer) => {
    const recorded = structuredClone(
      RECORDED_STATES.find(({ state }) => state === "beside_to_ship"),
    );
    if (!recorded) throw new Error("No run that ships beside its plan is recorded");
    // The box is for whoever answers. The others read the question in its row.
    recorded.thread.addressees = recorded.thread.addressees.filter(
      ({ to }) => mayAnswer || to.kind !== "decision",
    );
    onScreen();
    new Layout();
    const daemon = new RecordedDaemon(recorded);
    renderRunApp(daemon, `/runs/${recorded.run.id}`);
    await settle();
    daemon.chatIsRead();
    await settle();

    const warning = screen.getByRole("button", { name: /^Six files were not in the plan\./ });
    expect(warning.closest(mayAnswer ? ".run-asked" : ".run-waiting")).toBeTruthy();
    await act(async () => warning.click());
    await settle();
    expect(words(document.querySelector(".run-side"))).toContain("tests/doubling.sh");
  });

  it("opens a step that is over with what its agent said, though the thread has no row of it", async () => {
    const recorded = RECORDED_STATES.find(({ state }) => state === "ship");
    if (!recorded) throw new Error("No run that ships is recorded");
    const { entries } = recorded.thread;
    const isItsRow = ({ body }: ThreadEntry) => body.kind === "step" && body.label === "cap";
    expect(entries.some(isItsRow)).toBe(false);
    onScreen();
    new Layout();
    const daemon = new RecordedDaemon(recorded);
    renderRunApp(daemon, `/runs/${recorded.run.id}`);
    await settle();
    daemon.chatIsRead();
    await settle();

    const plan = entries.findLast(({ body }) => body.kind === "plan");
    const card = document.getElementById(entryId(plan?.id ?? "")) as HTMLElement;
    const [step] = within(card).getAllByRole("button", { name: /Cap the delay at 30 seconds/ });
    await act(async () => step?.click());
    await settle();
    const beside = words(document.querySelector(".run-side-body"));
    expect(beside).toContain("What its agent said");
    expect(beside).toContain("The delay grows without a limit.");
    expect(beside).toContain("Attempt 9 now waits 30 seconds");
  });
});
