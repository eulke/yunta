// @vitest-environment jsdom
// Each state of a run as the daemon's own suite records it, painted: the words the daemon says of
// each thing stand in that thing's own row, and the box offers what the daemon offers.
//
// Reached by: `crates/testkit/data/run_thread.json`, `crates/engine/src/thread/`.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { cleanup, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { shortRunId } from "../../lib/format";
import type { DecisionView, RunThread, RunView, ThreadEntryBody } from "../../protocol/generated";
import {
  Layout,
  offScreen,
  onScreen,
  passes,
  RunDaemon,
  renderRunApp,
  settle,
} from "./runWindowApp";
import type { VoicePage } from "./runWindowScript";
import { entryId } from "./thread/Thread";

/** What a daemon answers about a run in one state. */
interface RecordedState {
  state: string;
  run: RunView;
  thread: RunThread;
  decision: DecisionView | null;
  plan: unknown;
  changes: { files: { path: string }[] } | null;
  voice: Record<string, VoicePage["items"]> | null;
}

const STATES: RecordedState[] = JSON.parse(
  readFileSync(
    join(
      dirname(fileURLToPath(import.meta.url)),
      "../../../../crates/testkit/data/run_thread.json",
    ),
    "utf8",
  ),
);

class RecordedDaemon extends RunDaemon {
  constructor(private readonly recorded: RecordedState) {
    super("planning");
    const { run, thread, decision, plan, changes } = recorded;
    this.at = { run, thread, decisions: decision ? [decision] : [], models: [] };
    if (plan) this.answers["run.plan"] = () => plan;
    if (changes) this.answers["run.changes"] = () => changes;
  }

  protected override thread(): RunThread {
    return this.at.thread;
  }

  protected override voice({ session_id }: { session_id: string }): VoicePage {
    return { items: this.recorded.voice?.[session_id] ?? [], next_cursor: null } as VoicePage;
  }
}

/** The words of an entry that its row shows without being opened. */
function wordsOf(body: ThreadEntryBody): (string | null | undefined)[] {
  switch (body.kind) {
    case "request":
    case "message":
    case "fact":
      return [body.text];
    case "step":
      return [body.label, body.state === "working" ? body.by : body.summary || body.by];
    case "plan":
      return body.standing === "replaced"
        ? [body.headline]
        : [
            body.headline,
            body.summary,
            ...body.tasks.flatMap(({ title, paths, proof }) => [title, ...paths, proof]),
            ...body.choices.flatMap(({ question, picked }) => [question, picked.name]),
          ];
    case "checks":
      return [body.label, ...body.failures.map(({ output }) => output)];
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

  it.each(STATES)("is painted in the daemon's words: $state", async (recorded) => {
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
    const recorded = STATES.find(({ state }) => state === "plan_gate_round_2");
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
