// @vitest-environment jsdom
// A step the run came back to, in the window of a run that a repair brought through: one row for the
// step, the count of its visits beside its name, and inside it each visit with what ran between.
//
// Reached by: `crates/testkit/data/run_thread.json`, `crates/engine/src/thread/`,
// `crates/domain/src/visits.rs`.

import { act, cleanup, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ThreadEntry } from "../../protocol/generated";
import { RECORDED_STATES, RecordedDaemon } from "./recordedRuns";
import { entryId } from "./rowIds";
import { insideOf } from "./runWindow";
import {
  FRAME,
  Layout,
  offScreen,
  onScreen,
  passes,
  ROW,
  renderRunApp,
  settle,
} from "./runWindowApp";

const CHECK = "step:check:4";
const SAYS = "Visited 4 times: failed 3 times, then done";
/** How much of the pane stays over an entry the thread goes to. */
const GAP = 14;

afterEach(() => {
  cleanup();
  offScreen();
});

function recordedAs(state: string) {
  const recorded = RECORDED_STATES.find((it) => it.state === state);
  if (!recorded) throw new Error(`no run is recorded as \`${state}\``);
  return recorded;
}

async function open(recorded: ReturnType<typeof recordedAs>, search = "") {
  const { run, thread } = recorded;
  onScreen();
  const layout = new Layout();
  vi.setSystemTime(Math.max(...thread.entries.map(({ at }) => at)));
  const daemon = new RecordedDaemon(recorded);
  daemon.answers["workflow.graph"] = () => ({
    workflow: run.workflow,
    nodes: run.route.nodes.map(({ path }) => ({ id: path })),
    edges: [],
  });
  renderRunApp(daemon, `/runs/${run.id}${search}`);
  await settle();
  daemon.chatIsRead();
  await settle();
  const user = userEvent.setup({ advanceTimers: (ms) => vi.advanceTimersByTimeAsync(ms) });
  return { daemon, layout, user };
}

const opens = async (state: string, search = "") => (await open(recordedAs(state), search)).user;

function entry(id: string): HTMLElement {
  const row = document.getElementById(entryId(id));
  if (!row) throw new Error(`the thread has no \`${id}\``);
  return row;
}

const lines = (row: HTMLElement) =>
  [...row.querySelectorAll(".run-earlier > li")].map((line) =>
    [...line.querySelectorAll(".run-nth, .run-step-says")]
      .map((part) => part.textContent?.replace(/\s+/g, " ").trim())
      .join(" · "),
  );

describe("a step the run came back to", () => {
  let user: Awaited<ReturnType<typeof opens>>;
  beforeEach(async () => {
    user = await opens("repaired");
  });

  it("is one row, whose name has the sentence of its visits once", () => {
    const row = entry(CHECK);
    const button = within(row).getByRole("button", { name: /check/ });
    expect(button.textContent).toContain(SAYS);
    expect(row.textContent?.split(SAYS)).toHaveLength(2);
    expect(document.getElementById(entryId("step:check:1"))).toBeNull();
    expect(document.getElementById(entryId("step:fix:1"))).toBeNull();
  });

  it("opens each visit by its number, with what ran between them", async () => {
    const row = entry(CHECK);
    await user.click(within(row).getByRole("button", { name: /check/ }));
    await user.click(within(row).getByRole("button", { name: SAYS }));
    expect(lines(row)).toEqual([
      "1st · failed 1 of 4 waits are in the table",
      " · fix The wait of attempt 1 is in the table.",
      "2nd · failed 2 of 4 waits are in the table",
      " · fix The wait of attempt 2 is in the table.",
      "3rd · failed 3 of 4 waits are in the table",
      " · fix The wait of attempt 3 is in the table.",
    ]);
    await user.click(within(row).getByRole("button", { name: /^1st/ }));
    expect(row.querySelector(".run-output")?.textContent).toBe("1 of 4 waits are in the table");
  });

  it("is what a stop of the rail opens, and a step held inside another gets the focus", async () => {
    const rail = screen.getByRole("list", { name: "Steps" });
    const check = within(rail).getByRole("button", { name: `check, done. ${SAYS}` });
    expect(check.querySelector(".visits-pill")?.textContent).toBe("4");
    await user.click(check);
    expect(document.activeElement?.closest("[data-row]")?.id).toBe(entryId(CHECK));
    within(entry(CHECK)).getByRole("button", { name: SAYS, expanded: false });

    await user.click(within(rail).getByRole("button", { name: "fix, done" }));
    await passes(1);
    expect(document.activeElement?.id).toBe(entryId("step:fix:3"));
  });
});

describe("the row of a visit, once the run comes back to its step", () => {
  const recorded = recordedAs("repaired");
  const [request, write, last] = recorded.thread.entries as [ThreadEntry, ThreadEntry, ThreadEntry];
  const [check1, fix1, check2, fix2] = insideOf(last) as [
    ThreadEntry,
    ThreadEntry,
    ThreadEntry,
    ThreadEntry,
  ];
  const [CHECK1, FIX1] = [check1.id, fix1.id];
  const START = [request.id, write.id];
  type Step = Extract<ThreadEntry["body"], { kind: "step" }>;
  const says = (row: ThreadEntry, ...said: Partial<Step>[]): ThreadEntry => ({
    ...row,
    body: Object.assign({}, row.body as Step, ...said),
  });
  const isAtWork = { state: { kind: "running" }, ended_at: null } as const;
  /** The row of `check` at work, at the visit that comes after what it has inside. */
  const working = (visit: number, inside: ThreadEntry[]): ThreadEntry => ({
    ...says(last, isAtWork, {
      visit,
      sign: {
        total: visit,
        title: `Visit ${visit}`,
        parts: [{ mark: "failed", count: visit - 1, said: "failed before" }],
      },
      inside,
    }),
    id: `step:check:${visit}`,
  });
  const second = working(2, [check1, fix1]);
  /** The second visit once it ended, with nothing after it. */
  const failedAgain = says(check2, {
    over: false,
    sign: {
      total: 2,
      title: "Visited 2 times",
      parts: [{ mark: "failed", count: 2, said: "failed both" }],
    },
    inside: [check1, fix1],
  });
  const third = working(3, [check1, fix1, check2, fix2]);

  /** What the agents said, with a command that the one of `fix` ran in its first visit. */
  const voice = structuredClone(recorded.voice ?? {});
  const [session = ""] = fix1.body.kind === "step" ? fix1.body.sessions : [];
  const [, call] = Object.values(recordedAs("two_decisions").voice ?? {})[0] ?? [];
  if (!call) throw new Error("no agent is recorded with a command that it ran");
  voice[session]?.push({ ...call, run_id: recorded.run.id, session_id: session });

  /** The run once `fix` ended its first visit, and the way it goes on. */
  async function repairs(entries = [request, write, check1, fix1]) {
    const { daemon, layout, user } = await open({
      ...recorded,
      thread: { ...recorded.thread, entries },
      voice,
    });
    const goesOnWith = async (...rows: ThreadEntry[]) => {
      const revision = daemon.at.run.revision + 1;
      const thread = { ...daemon.at.thread, revision, entries: [request, write, ...rows] };
      daemon.at = { ...daemon.at, run: { ...daemon.at.run, revision }, thread };
      await act(async () => daemon.says(daemon.at));
      await settle();
      await layout.changed();
    };
    /** The connection drops and comes back, with the run as it was. */
    const reconnects = async () => {
      await act(async () => daemon.loses());
      await passes(5_000);
      await settle();
      await layout.changed();
    };
    return { goesOnWith, reconnects, layout, user };
  }

  const pane = () => screen.getByRole("region", { name: "Thread" });
  /** The rows of the thread. The ones that another holds are not among them. */
  const rows = () =>
    Array.from(pane().firstElementChild?.children ?? [], (row) => row.getAttribute("data-row"));
  const line = (id: string) => within(entry(id)).getAllByRole("button")[0] as HTMLElement;
  const isOpen = (id: string) => line(id).getAttribute("aria-expanded") === "true";
  const command = (id: string) =>
    entry(id).querySelector<HTMLElement>(".run-call > summary") as HTMLElement;
  /** The person scrolls the thread, by its top. */
  const scrollsTo = async (top: number) => {
    await act(async () => {
      pane().scrollTop = top;
      pane().dispatchEvent(new Event("scroll"));
    });
  };
  /** The person presses `on` and takes the keyboard out of it. */
  const pressesAndLeaves = async (user: Awaited<ReturnType<typeof opens>>, on: HTMLElement) => {
    await user.click(on);
    await passes(FRAME);
    act(() => on.blur());
  };

  it("goes inside the one that comes, for a person who follows the run", async () => {
    const { goesOnWith } = await repairs();
    expect(rows()).toEqual([...START, CHECK1, FIX1]);
    await goesOnWith(second);
    expect([rows(), isOpen(second.id)]).toEqual([[...START, second.id], true]);
  });

  it("stands where it was for a person over the end, and the ones that come are new", async () => {
    const { goesOnWith } = await repairs();
    await scrollsTo(ROW * 1.5);
    const before = Layout.under(CHECK1);
    for (const { comes, stand, isNew } of [
      { comes: [second], stand: [second.id], isNew: "1 new" },
      { comes: [failedAgain, fix2], stand: [second.id, fix2.id], isNew: "2 new" },
      { comes: [third], stand: [second.id, fix2.id, third.id], isNew: "3 new" },
    ]) {
      await goesOnWith(...comes);
      expect(rows()).toEqual([...START, CHECK1, FIX1, ...stand]);
      expect(Layout.under(CHECK1)).toBe(before);
      screen.getByRole("button", { name: isNew });
    }
    expect(entry(second.id).querySelector(".visits-pill")?.textContent).toBe("2");
  });

  it("goes inside with the first one that comes after they go back to the end", async () => {
    const { goesOnWith, reconnects, user } = await repairs();
    await scrollsTo(ROW * 1.5);
    await goesOnWith(second);
    await user.click(screen.getByRole("button", { name: "1 new" }));
    await reconnects();
    expect(rows()).toEqual([...START, CHECK1, FIX1, second.id]);
    await goesOnWith(third);
    expect(rows()).toEqual([...START, third.id]);
  });

  it.each([
    { did: "has the keyboard in it", does: async () => act(() => line(FIX1).focus()) },
    { did: "opened it", does: (user: never) => pressesAndLeaves(user, line(FIX1)) },
  ])("stands at the end for a person who $did, until they leave it", async ({ does }) => {
    const { goesOnWith, user } = await repairs();
    await does(user as never);
    const as = () => [entry(FIX1), isOpen(FIX1), document.activeElement];
    const before = as();
    for (const next of [second, third]) {
      await goesOnWith(next);
      expect(rows()).toEqual([...START, FIX1, next.id]);
      expect(as()).toEqual(before);
    }
    if (isOpen(FIX1)) await pressesAndLeaves(user, line(FIX1));
    else act(() => line(FIX1).blur());
    await goesOnWith(third);
    expect(rows()).toEqual([...START, third.id]);
  });

  it("stays open once it ended, for a person who has the keyboard in it", async () => {
    const { goesOnWith } = await repairs();
    await goesOnWith(second);
    act(() => line(second.id).focus());
    await goesOnWith(failedAgain);
    expect([isOpen(second.id), document.activeElement]).toEqual([true, line(second.id)]);
  });

  it("stands with the command that the person opened in it", async () => {
    const { goesOnWith, user } = await repairs([request, write, check1, says(fix1, isAtWork)]);
    await pressesAndLeaves(user, command(FIX1));
    for (const comes of [[check1, fix1], [second]]) {
      await goesOnWith(...comes);
      expect(rows()).toContain(FIX1);
      expect([isOpen(FIX1), command(FIX1).closest("details")?.open]).toEqual([true, true]);
    }
  });

  it("goes inside a taller one, which shows its first line", async () => {
    const { goesOnWith, layout } = await repairs();
    layout.heights.set(entryId(second.id), ROW * 3);
    await goesOnWith(second);
    expect(Layout.under(second.id)).toBe(GAP);
  });

  it("goes inside a shorter one, which is in sight for a person who had closed it", async () => {
    const { goesOnWith, layout, user } = await repairs();
    await pressesAndLeaves(user, line(FIX1));
    const closes = () => layout.heights.set(entryId(FIX1), ROW / 4);
    document.addEventListener("click", closes, { once: true });
    await pressesAndLeaves(user, line(FIX1));
    await layout.changed();
    expect(Layout.under(FIX1)).toBe(0);
    layout.heights.set(entryId(second.id), ROW / 2);
    await goesOnWith(second);
    expect(rows()).toEqual([...START, second.id]);
    expect(Layout.under(second.id)).toBe(ROW / 2);
  });
});

it("a run of the checks that a later one replaced is a line in the past", async () => {
  await opens("ship");
  const first = entry("checks:ship:1");
  expect(first.querySelector("[data-over=true]")).toBeTruthy();
  expect(within(first).getByRole("button", { expanded: false })).toBeTruthy();
  expect(first.querySelector(".visits-pill")).toBeNull();
  const last = entry("checks:ship:2");
  expect(last.querySelector("[data-over=true]")).toBeNull();
  expect(last.querySelector(".visits-pill")?.textContent).toBe("2");
});

it("the checks of a delivery have a stop that leads to them, with the count of their visits", async () => {
  const user = await opens("ship");
  const rail = screen.getByRole("list", { name: "Steps" });
  await user.click(within(rail).getByRole("button", { name: /^tests, done\. Visited 2 times/ }));
  expect(document.activeElement?.id).toBe(entryId("checks:ship:2"));
});

it("the map opens the card of a step the keyboard is on", async () => {
  const user = await opens("repaired", "?record=steps");
  await passes(1);
  await user.click(screen.getByRole("button", { name: "Show the map" }));
  const map = screen.getByRole("region", { name: "Map of the workflow" });
  act(() =>
    within(map)
      .getByRole("button", { name: /^check/ })
      .focus(),
  );
  expect(document.querySelector(".count-card")?.textContent).toContain("Visited 4 times");
});

it("the record has one line for each visit, with when it began", async () => {
  await opens("repaired", "?record=steps");
  const record = document.querySelector(".run-side-body") as HTMLElement;
  const times = [...record.querySelectorAll(".run-record-times")].map((list) =>
    [...list.children].map((line) => line.textContent?.replace(/\s+/g, " ")),
  );
  const ofCheck = times.find((of) => of.length === 4);
  expect(ofCheck?.[0]).toMatch(/^1st ?failed · exit 1.* · event 12$/);
  expect(ofCheck?.[3]).toMatch(/^4th ?done · after fix.* · event 45$/);
  expect(record.textContent).not.toContain("Failed attempts");
});
