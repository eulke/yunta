// @vitest-environment jsdom
// Another model in the window of a run, for what no case of its script says: the sign of a row at
// rest, the line beside what an agent is at, how a relay moves, what a keyboard does with it, and
// the way to who takes over the next time and back.
//
// Reached by: `web/src/features/models/relay.ts`, `web/src/features/runs/runWindow.ts`,
// `crates/protocol/src/thread.rs`, `crates/protocol/src/views.rs`.

import { act, cleanup, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type {
  Role,
  RunThread,
  SessionView,
  StandInView,
  VoiceMessage,
} from "../../protocol/generated";
import {
  Layout,
  offScreen,
  onScreen,
  paneIsRead,
  ROW,
  RUN_ADDRESS,
  RunDaemon,
  renderRunApp,
  settle,
} from "./runWindowApp";
import { withCards } from "./runWindowPlan";
import { named, SCRIPT } from "./runWindowScript";

/** The session that caps the delay, the one that goes on with its work, and the entry of the step. */
const CAP = "01J000000000000000000S0CAP";
const SOL = "01J00000000000000000S0CAP2";
const CAP_STEP = "step:build:cap";
const FLAGGED: StandInView = { model_name: "Opus 4.8", from: "Opus 5.6", because: "flagged" };
const RELAY = "Opus 5.6 then Opus 4.8, flagged request";
const WHY = "Opus 5.6 does not take requests flagged as unsafe. Claude Code chose Opus 4.8.";

beforeEach(() => vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true));
afterEach(() => {
  cleanup();
  offScreen();
});

/** The run at `moment`, on the screen of an `role`. */
async function opened(moment: string, role: Role = "approver", at = RUN_ADDRESS) {
  onScreen();
  const layout = new Layout();
  const daemon = new CapDaemon(moment, role);
  const user = userEvent.setup({ delay: null });
  const app = renderRunApp(daemon, at);
  await settle();
  return { daemon, layout, user, ...app };
}

class CapDaemon extends RunDaemon {
  /** The steps of the thread as a test needs them, by entry. */
  steps: Record<string, object> = {};

  protected override thread(): RunThread {
    const told = structuredClone(super.thread());
    for (const { id, body } of told.entries) {
      if (body.kind === "step") Object.assign(body, this.steps[id]);
    }
    return {
      ...told,
      entries: withCards([named(SCRIPT.entries, "plan_building"), ...told.entries]),
    };
  }

  /** The agent that caps the delay says `text`, by the model `standIn` when there is one. */
  async tells(seq: number, text: string, standIn?: StandInView) {
    await this.sends({ seq, kind: "voice", text, ...(standIn ? { stand_in: standIn } : {}) });
  }

  /** Its agent runs `command`, by the model `stand_in` when there is one. */
  async runs(
    seq: number,
    command: string,
    said: Pick<Partial<VoiceMessage>, "session_id" | "stand_in"> = {},
  ) {
    await this.sends({ ...callOf(seq, command), kind: "tool_started", ...said });
  }

  /** Its turn ends, and nobody said how `command` did. */
  async leaves(seq: number, command: string) {
    await this.sends({ ...callOf(seq, command), kind: "tool_incomplete" });
  }

  async sends(said: Pick<VoiceMessage, "seq" | "kind" | "text"> & Partial<VoiceMessage>) {
    const run_id = SCRIPT.run.id;
    const message = { run_id, session_id: CAP, turn: 1, first_seq: said.seq, at: SCRIPT.now };
    await act(async () => {
      const topic = `run:${run_id}/voice`;
      this.push({ kind: "run_voice", topic, run_id, message: { ...message, ...said } } as never);
    });
    await settle();
  }
}

const callOf = (seq: number, command: string) => ({
  seq,
  text: "",
  tool_call: { id: seq, name: "bash", command },
});

const row = (entry = CAP_STEP) => {
  const step = document.getElementById(`entry-${entry}`)?.querySelector<HTMLElement>(".run-step");
  if (!step) throw new Error(`the thread has no step \`${entry}\``);
  return step;
};
const relay = (within_: HTMLElement = row()) =>
  within(within_).getByRole("button", { name: RELAY });
const isOpen = (button: HTMLElement) => button.getAttribute("aria-expanded") === "true";
const beside = () =>
  [...row().querySelectorAll<HTMLElement>(".run-said")].map(({ dataset }) => dataset.along ?? null);

it.each([
  {
    says: "2 files",
    by: "builder · Opus 5.6 → Opus 4.8",
    sign: "builder · Opus 5.6 then Opus 4.8",
  },
  { says: "2 files", by: "builder · Opus 5.6 + Opus 4.8", sign: "builder · Opus 5.6 and Opus 4.8" },
  { says: "", by: "builder · Opus 5.6 → Opus 4.8", sign: null },
  { says: "2 files", by: "builder · Opus 5.6", sign: null },
])("a row at rest that says `$says` of $by has the sign $sign", async ({ says, by, sign }) => {
  onScreen();
  new Layout();
  const daemon = new CapDaemon("capping_on_opus_4_8");
  const changed = by !== "builder · Opus 5.6";
  daemon.steps[CAP_STEP] = { state: "done", summary: says, by, model_changed: changed };
  const user = userEvent.setup({ delay: null });
  renderRunApp(daemon, RUN_ADDRESS);
  await settle();
  const step = within(row()).getByRole("button");
  expect(step.querySelector(".run-step-says")?.textContent).toBe(says || by);
  expect(within(step).queryByRole("img")?.getAttribute("aria-label") ?? null).toBe(sign);
  expect(within(step).queryByRole("img")?.getAttribute("title") ?? null).toBe(sign);

  await user.click(step);
  await settle();
  expect(step.querySelector(".run-step-says")?.textContent).toBe(by);
  expect(within(step).queryByRole("img")).toBeNull();
});

it("runs its line along what the agent is at, until the model of the person is back", async () => {
  const { daemon } = await opened("building");
  await daemon.tells(1, "I read the policy first.");
  await daemon.tells(2, "The limit lives in one place.", FLAGGED);
  await daemon.runs(3, "cargo test cap", { stand_in: FLAGGED });
  const live = () => row().querySelector(".run-said:last-child > .run-tool-line")?.textContent;
  expect(live()).toContain("Running cargo test cap");
  expect(beside()).toEqual([null, "through", "through", "goes_on", "goes_on"]);

  await daemon.tells(4, "I cap it there.");
  expect(live()).toContain("cargo test cap");
  expect(beside()).toEqual([null, "through", "through", "ends", null, null]);
});

it("names the other model after its words, and nobody after the ones of the person's", async () => {
  const { daemon } = await opened("building");
  await daemon.tells(1, "I read the policy first.");
  await daemon.tells(2, "The limit lives in one place.", FLAGGED);
  const [own, other] = row().querySelectorAll(".run-prose");
  expect(own?.textContent).toBe("I read the policy first.");
  expect(other?.lastElementChild?.className).toBe("run-by");
  expect(other?.lastElementChild?.textContent).toBe("Opus 4.8");
});

it("keeps each profile with its own words when a fallback uses the same model", async () => {
  onScreen();
  new Layout();
  const daemon = new CapDaemon("capping_on_sol");
  const { run } = daemon.at;
  run.sessions = run.sessions
    .map<SessionView>((session) => {
      if (session.id === CAP) return { ...session, icon: "fox" };
      if (session.id !== SOL) return session;
      return {
        ...session,
        icon: "owl",
        provider: "claude",
        cli: "claude",
        model: "claude-opus-5-6",
        model_name: "Opus 5.6",
      };
    })
    .reverse();
  renderRunApp(daemon, RUN_ADDRESS);
  await settle();
  await daemon.tells(1, "I started here.");
  await daemon.sends({ session_id: SOL, seq: 1, kind: "voice", text: "I finished here." });
  const first = within(row()).getByRole("article", { name: "builder" });
  const next = within(row()).getByRole("article", { name: "second" });
  expect(within(first).getByText("I started here.")).toBeTruthy();
  expect(within(next).getByText("I finished here.")).toBeTruthy();
  expect(first.querySelector('[data-face="fox"]')).toBeTruthy();
  expect(next.querySelector('[data-face="owl"]')).toBeTruthy();
});

it("says why with the keyboard, and says it nowhere before", async () => {
  const { daemon, user } = await opened("building", "admin");
  await daemon.tells(1, "The limit lives in one place.", FLAGGED);
  await daemon.moves("capping_on_opus_4_8");
  await settle();
  const button = relay();
  expect(isOpen(button)).toBe(false);
  expect(screen.queryByRole("link", { name: "Choose who takes over" })).toBeNull();
  const why = document.getElementById(button.getAttribute("aria-controls") ?? "");
  expect(why?.hidden).toBe(true);

  button.focus();
  await user.keyboard("{Enter}");
  await settle();
  expect(isOpen(button)).toBe(true);
  expect(document.activeElement).toBe(button);
  expect(why?.textContent).toBe(`${WHY} Choose who takes over`);
  await user.tab();
  const link = screen.getByRole("link", { name: "Choose who takes over" });
  expect(document.activeElement).toBe(link);
  await user.tab({ shift: true });
  await user.keyboard(" ");
  await settle();
  expect(isOpen(button)).toBe(false);
});

it("opens in the evidence of a step and in the thread apart", async () => {
  const { daemon, user } = await opened(
    "capping_on_opus_4_8",
    "approver",
    `${RUN_ADDRESS}?place=step:cap`,
  );
  await paneIsRead();
  await daemon.tells(1, "The limit lives in one place.", FLAGGED);
  const pane = screen.getByRole("complementary");
  await user.click(relay(pane));
  await settle();
  expect([isOpen(relay(pane)), isOpen(relay())]).toEqual([true, false]);
  expect(pane.textContent).toContain(WHY);
});

/** The words of the relays that move as they come in. */
const moving = () =>
  [...document.querySelectorAll(".run-said[data-fresh=true] button")].map((it) => it.ariaLabel);

it("moves a relay that comes in while the person looks, and none that was there", async () => {
  const { daemon, user } = await opened("building");
  await daemon.tells(1, "I read the policy first.");
  await daemon.tells(2, "The limit lives", FLAGGED);
  expect(moving()).toEqual([RELAY]);
  await daemon.moves("capping_on_opus_4_8");
  await settle();

  for (const _ of ["closes", "opens"]) {
    await user.click(within(row()).getAllByRole("button")[0] as HTMLElement);
    await settle();
  }
  expect(relay()).toBeTruthy();
  expect(moving()).toEqual([]);
});

// A relay that is put there again is read out again, and closes under who reads it.
it("stays the same relay, open, while the run goes on", async () => {
  const { daemon, user } = await opened("building");
  await daemon.tells(1, "I read the policy first.");
  await act(async () => daemon.moves("capping_on_opus_4_8"));
  await settle();
  const button = relay();
  await user.click(button);
  await settle();
  expect(row().textContent).toContain(WHY);

  await daemon.tells(2, "The limit lives in one place.", FLAGGED);
  await daemon.tells(3, "I cap it there.");
  await act(async () => daemon.moves("capping_back_on_opus_5_6"));
  await settle();
  expect(relay()).toBe(button);
  expect(isOpen(button)).toBe(true);
  expect(row().textContent).toContain(WHY.replace(/\.$/, " for this one."));
});

it("keeps apart the calls of two sessions of one step, and says which one never ended", async () => {
  const { daemon } = await opened("capping_on_sol");
  await daemon.leaves(1, "cargo test cap");
  await daemon.runs(1, "cargo test api", { session_id: SOL });
  const calls = [...row().querySelectorAll<HTMLElement>(".run-call")];
  expect(calls.map(({ dataset }) => dataset.status)).toEqual(["incomplete"]);
  expect(calls[0]?.textContent).toContain("cargo test cap");
  expect(calls[0]?.textContent).toContain("incomplete");
  expect(row().querySelector(".run-said:last-child > .run-tool-line")?.textContent).toContain(
    "Running cargo test api",
  );
});

it("moves the relay to a session that goes on with the work of another", async () => {
  const { daemon } = await opened("building");
  await daemon.tells(1, "I read the policy first.");
  daemon.voices.set(SOL, "sol_goes_on");
  await act(async () => daemon.moves("capping_on_sol"));
  await settle();
  expect(moving()).toEqual(["Opus 5.6 then GPT 6.2 Sol, flagged request"]);
});

it("moves nothing for who asked for less motion", async () => {
  document.documentElement.dataset.reducedMotion = "true";
  try {
    const { daemon } = await opened("building");
    await daemon.tells(1, "The limit lives", FLAGGED);
    expect(relay()).toBeTruthy();
    expect(moving()).toEqual([]);
  } finally {
    delete document.documentElement.dataset.reducedMotion;
  }
});

it("names a workflow default without linking to a same-name profile's fallbacks", async () => {
  onScreen();
  new Layout();
  const daemon = new CapDaemon("capping_on_opus_4_8", "admin");
  const step = daemon.at.run.route.nodes.find(({ path }) => path === "build");
  if (!step) throw new Error("the run needs a build step");
  step.seats = [
    {
      role: "builder",
      agent_profile: "builder",
      model: "Opus 5.6",
      picked: false,
      binding: { role: "builder", source: "workflow" },
    },
  ];
  renderRunApp(daemon, RUN_ADDRESS);
  await settle();
  await daemon.tells(1, "The limit lives in one place.", FLAGGED);
  expect(row().querySelector(".run-step-says")?.textContent).toContain("workflow default");
  await userEvent.setup({ delay: null }).click(relay());
  await settle();
  expect(screen.queryByRole("link", { name: "Choose who takes over" })).toBeNull();
});

it("leads to who takes over the next time, and back to where the person was", async () => {
  const { daemon, router, user } = await opened("capping_on_opus_4_8", "admin");
  await daemon.tells(1, "The limit lives in one place.", FLAGGED);
  const others = within(row("step:plan:1")).getByRole("button");
  await user.click(others);
  await settle();
  await user.click(relay());
  await settle();
  const pane = document.querySelector(".run-scroll");
  if (!pane) throw new Error("the window has no thread");
  // Off the place where a window starts, with the row of the relay in sight.
  pane.scrollTop = ROW * 2 + 40;
  await act(async () => pane.dispatchEvent(new Event("scroll")));
  const stood = Layout.under(CAP_STEP);

  await user.click(screen.getByRole("link", { name: "Choose who takes over" }));
  await settle();
  const { pathname, search, hash } = router.state.location;
  expect([pathname, search, hash]).toEqual([
    "/settings/project",
    { project: "payments-api", takes_over_from: "builder" },
    "profiles",
  ]);

  await act(async () => router.history.back());
  await settle();
  const link = screen.getByRole("link", { name: "Choose who takes over" });
  expect(document.activeElement).toBe(link);
  expect(isOpen(relay())).toBe(true);
  expect(isOpen(within(row("step:plan:1")).getAllByRole("button")[0] as HTMLElement)).toBe(true);
  expect(Layout.under(CAP_STEP)).toBe(stood);

  // From another way in, the window starts where it always does.
  await user.click(screen.getByRole("link", { name: "Go elsewhere" }));
  await settle();
  await user.click(screen.getByRole("link", { name: "Open the run" }));
  await settle();
  expect(isOpen(relay())).toBe(false);
});
