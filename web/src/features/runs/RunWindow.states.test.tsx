// @vitest-environment jsdom
// Each state of a run as the daemon's own suite records it, painted: the words the daemon says of
// each thing stand in that thing's own row, and the box offers what the daemon offers.
//
// Reached by: `crates/testkit/data/run_thread.json`, `crates/engine/src/thread/`.

import { cleanup, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { shortRunId } from "../../lib/format";
import type { ThreadEntryBody } from "../../protocol/generated";
import { RECORDED_STATES, RecordedDaemon } from "./recordedRuns";
import { entryId } from "./rowIds";
import { Layout, offScreen, onScreen, passes, renderRunApp, settle } from "./runWindowApp";

/** The words of an entry that its row shows without being opened. */
function wordsOf(body: ThreadEntryBody): (string | null | undefined)[] {
  switch (body.kind) {
    case "request":
    case "message":
    case "fact":
      return [body.text];
    case "step":
      return [body.label, body.state.kind === "running" ? body.by : body.summary || body.by];
    case "plan":
      return body.standing === "replaced"
        ? [body.headline]
        : [
            // Once it is built, the title counts its tasks and the headline would say it twice.
            ...(body.standing === "proposed" ? [body.headline] : []),
            body.summary,
            ...body.tasks.flatMap(({ title, paths, proof }) => [title, ...paths, proof]),
            ...body.choices.flatMap(({ question, choice }) => [question, choice]),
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
      for (const says of wordsOf(body)) {
        if (says) expect(row, id).toContain(says.trim().replace(/\s+/g, " "));
      }
    }
    const [first] = thread.addressees;
    if (first) expect(screen.getByPlaceholderText(first.prompt)).toBeTruthy();
    else expect(document.getElementById("run-message")).toBeNull();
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
});
