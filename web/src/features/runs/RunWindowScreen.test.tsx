// @vitest-environment jsdom
// What the window of a run does on a page besides what its script says: where the thread stands
// while the run goes on, what opens beside it, where the focus goes, what its keys do, and what a
// person wrote is still there after. `RunWindow.script.test.tsx` runs the script on the same page.
//
// Reached by: `web/src/routes/router.tsx`, `web/src/lib/settleAfterPress.ts`, `web/src/features/runs/Box.tsx`, `web/src/features/runs/runWindow.ts`.

import { act, cleanup, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { meterOf } from "../../components/usageCases";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type { RouteStop, SubscriptionEvent, ThreadEntry } from "../../protocol/generated";
import { queryKeys } from "../../protocol/queries";
import {
  type Asked,
  FRAME,
  Layout,
  offScreen,
  onScreen,
  paneIsRead,
  passes,
  ROW,
  RUN_ADDRESS,
  RunDaemon,
  renderRunApp,
  settle,
} from "./runWindowApp";
import { named, SCRIPT, type VoicePage } from "./runWindowScript";

const CAP_AGENT = "01J000000000000000000S0CAP";
const SCOPE = "01J000000000000000000SC0PE";
/** How much of the pane stays over an entry the thread goes to. */
const GAP = 14;

type Said = VoicePage["items"][number];

/** A daemon that lost the workflow of the run, so that it knows the run and cannot tell it. */
class ForgetfulDaemon extends RunDaemon {
  protected override answerRead(asked: Asked): void {
    if (asked.method !== "run.thread") super.answerRead(asked);
    else
      asked.refuse({ code: "refused", problem: "Its workflow is gone. `yunta status` shows it." });
  }
}

/** A daemon that takes its time to read what the agents said. */
class SlowToReadDaemon extends RunDaemon {
  private kept: Asked[] | null = [];
  /** What the agent of `cap` said, where a test says it by hand. */
  said: Said[] | null = null;

  protected override voice(asked: { session_id: string; before?: string }) {
    const { said } = this;
    const isByHand = said && asked.session_id === CAP_AGENT;
    return isByHand ? { items: said, next_cursor: null } : super.voice(asked);
  }

  protected override answerRead(asked: Asked): void {
    if (this.kept && asked.method === "run.voice") this.kept.push(asked);
    else super.answerRead(asked);
  }

  hasRead(): void {
    const kept = this.kept ?? [];
    this.kept = null;
    for (const asked of kept) this.answerRead(asked);
  }
}

let layout: Layout;

/** Opens the run at `moment`, with a pane that shows one entry unless a test says more. */
async function open(
  moment: string,
  { byHand = false, at = RUN_ADDRESS, pane = ROW, daemon = new RunDaemon(moment) } = {},
) {
  onScreen({ byHand });
  layout = new Layout(pane);
  const app = renderRunApp(daemon, at);
  await settle();
  daemon.chatIsRead();
  await settle();
  return { daemon, ...app, user: userEvent.setup({ delay: null }) };
}

type Opened = Awaited<ReturnType<typeof open>>;

/** The run goes on to `moment`, and the page paints it. */
async function moves({ daemon }: Opened, moment: string) {
  await act(async () => daemon.moves(moment));
  await settle();
}

/** One more fact at the end of the thread, `count` times. */
async function arrive({ daemon }: Opened, count = 1) {
  const { at } = daemon;
  for (let time = 0; time < count; time += 1) {
    at.run.revision += 1;
    at.thread.revision = at.run.revision;
    at.thread.entries.push({
      id: `arrived:${at.run.revision}`,
      at: SCRIPT.now,
      body: { kind: "fact", text: `Revision ${at.run.revision}`, tone: "neutral" },
    } as ThreadEntry);
  }
  await act(async () => daemon.says(at));
  await settle();
  await layout.changed();
  return `arrived:${at.run.revision}`;
}

const thread = () => screen.getByRole("region", { name: "Thread" });
const message = () => document.getElementById("run-message") as HTMLTextAreaElement;
const button = (name: string | RegExp) => screen.getByRole("button", { name });
const evidence = () => document.querySelector<HTMLElement>(".run-side");
const sideChat = () => screen.queryByRole("complementary", { name: "Side chat" });
const confirmation = () => document.getElementById("run-confirmation");

/** How much of the thread is under what the pane shows, in pixels. */
function underTheFold(): number {
  const { scrollHeight, scrollTop, clientHeight } = thread();
  return scrollHeight - scrollTop - clientHeight;
}

async function scrollTo(top: number) {
  await act(async () => {
    thread().scrollTop = top;
    thread().dispatchEvent(new Event("scroll"));
  });
}

beforeEach(() => vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true));
afterEach(() => {
  cleanup();
  offScreen();
});

describe("the thread under the person who reads", () => {
  it("follows what arrives while they are at its end", async () => {
    const app = await open("building", { pane: ROW * 1.5 });
    expect(underTheFold()).toBe(0);
    await arrive(app);
    expect(underTheFold()).toBe(0);
  });

  it("starts at its end again when they come back to the run", async () => {
    const app = await open("building", { pane: ROW * 1.5 });
    await scrollTo(0);
    await app.user.click(screen.getByRole("link", { name: "Go elsewhere" }));
    await settle();
    await app.user.click(screen.getByRole("link", { name: "Open the run" }));
    await settle();
    expect(underTheFold()).toBe(0);
    await arrive(app);
    expect(underTheFold()).toBe(0);
  });

  it("shows the first line of what arrives taller than the pane, and stays there", async () => {
    const app = await open("building");
    layout.heights.set(`entry-arrived:${app.daemon.at.run.revision + 1}`, ROW * 3);
    const tall = await arrive(app);
    expect(Layout.under(tall)).toBe(GAP);
    await arrive(app);
    expect(Layout.under(tall)).toBe(GAP);
    expect(button("1 new")).toBeTruthy();
  });

  it("stays where they read when something arrives, says how much, and goes there", async () => {
    const app = await open("building", { pane: ROW * 1.5 });
    await scrollTo(ROW * 1.5);
    const before = Layout.under("step:plan:1");
    await arrive(app, 2);
    expect(Layout.under("step:plan:1")).toBe(before);
    await app.user.click(button("2 new"));
    expect(underTheFold()).toBe(0);
    expect(screen.queryByRole("button", { name: /new$/ })).toBeNull();
    await arrive(app);
    expect(underTheFold()).toBe(0);
  });

  it("has the keyboard once they go to what came with it", async () => {
    const app = await open("building", { pane: ROW * 1.5 });
    await scrollTo(ROW * 1.5);
    await arrive(app);
    act(() => button("1 new").focus());
    await app.user.keyboard("{Enter}");
    expect(underTheFold()).toBe(0);
    expect(document.activeElement).toBe(thread());
  });

  it("goes to its end with what they send, and follows what comes of it", async () => {
    const app = await open("building", { pane: ROW * 1.5 });
    await scrollTo(ROW * 1.5);
    await arrive(app);
    expect(underTheFold()).toBeGreaterThan(ROW);
    await app.user.type(message(), "Keep the constant private.");
    expect(underTheFold()).toBeGreaterThan(ROW);
    await app.user.click(button("Send to cap · builder"));
    await layout.changed();
    expect(underTheFold()).toBe(0);
    expect(thread().textContent).toContain("Keep the constant private.");
    await arrive(app);
    expect(underTheFold()).toBe(0);
  });

  it("stays where they read when they ask the side chat", async () => {
    const app = await open("building", { pane: ROW * 1.5 });
    await scrollTo(ROW * 1.5);
    const before = Layout.under("step:plan:1");
    await app.user.type(message(), "Is it on track?");
    await app.user.click(button("Ask in side chat"));
    await layout.changed();
    expect(Layout.under("step:plan:1")).toBe(before);
  });

  it("sends a question to an agent only after the writer chooses that agent", async () => {
    const { user, daemon } = await open("building");
    await user.type(message(), "Is it on track?");
    expect(button("Ask in side chat")).toBeTruthy();
    await user.click(button(/^Recipient:/));
    await user.click(screen.getByRole("menuitemradio", { name: "To cap · builder" }));
    expect(daemon.sent).toEqual([]);
    expect(button("Send to cap · builder")).toBeTruthy();
    await user.click(message());
    await user.keyboard("{Control>}{Enter}{/Control}");
    expect(daemon.sent.map(({ method }) => method)).toEqual(["session.steer"]);
  });

  it("keeps a draft private when the writer selects Side chat and edits the text", async () => {
    const { user, daemon } = await open("building");
    await user.type(message(), "Explain the change");
    await user.click(button(/^Recipient:/));
    await user.click(screen.getByRole("menuitemradio", { name: "Side chat" }));
    await user.type(message(), " in one line.");
    expect(daemon.sent).toEqual([]);
    cleanup();
    renderRunApp(daemon, RUN_ADDRESS);
    await settle();
    expect(message().value).toBe("Explain the change in one line.");
    expect(button("Ask in side chat")).toBeTruthy();
    await user.click(message());
    await user.keyboard("{Control>}{Enter}{/Control}");
    expect(daemon.sent.map(({ method }) => method)).toEqual(["side_chat.ask"]);
  });

  it("shows the selected session's profile even when the next agent uses the same model", async () => {
    const daemon = new RunDaemon("building");
    for (const session of daemon.at.run.sessions) {
      session.icon = session.id === CAP_AGENT ? "owl" : "cat";
    }
    const { user } = await open("building", { daemon });
    const recipient = button(/^Recipient:/);
    expect(recipient.querySelector('[data-face="owl"]')).toBeTruthy();
    expect(recipient.title).toContain("Agent profile builder");
    expect(recipient.getAttribute("aria-description")).toBe("Agent profile builder · owl");
    await user.click(recipient);
    const next = screen.getByRole("menuitemradio", { name: "To overflow · builder" });
    expect(next.querySelector('[data-face="cat"]')).toBeTruthy();
    expect(next.title).toContain("Agent profile builder");
    await user.click(next);
    expect(recipient.querySelector('[data-face="cat"]')).toBeTruthy();
    await user.click(recipient);
    await user.click(screen.getByRole("menuitemradio", { name: "Side chat" }));
    expect(recipient.querySelector("[data-face]")).toBeNull();
    expect(recipient.getAttribute("aria-label")).toBe("Recipient: Side chat");
    expect(recipient.getAttribute("aria-description")).toBe("Only you");
    expect(recipient.title).not.toContain("builder");
  });

  it("keeps Side chat selected while the writer replaces the entire message", async () => {
    const { user, daemon } = await open("building");
    await user.type(message(), "Explain the change.");
    await user.click(button(/^Recipient:/));
    await user.click(screen.getByRole("menuitemradio", { name: "Side chat" }));
    await user.clear(message());
    await user.type(message(), "Describe the risk.");
    expect(daemon.sent).toEqual([]);
    await user.keyboard("{Control>}{Enter}{/Control}");
    expect(daemon.sent).toMatchObject([
      { method: "side_chat.ask", params: { question: "Describe the risk." } },
    ]);
  });

  it("respects the agent chosen before the writer types a question", async () => {
    const { user, daemon } = await open("building");
    await user.click(button(/^Recipient:/));
    await user.click(screen.getByRole("menuitemradio", { name: "To cap · builder" }));
    await user.type(message(), "Can you add a test?");
    await user.keyboard("{Control>}{Enter}{/Control}");
    expect(daemon.sent).toMatchObject([
      { method: "session.steer", params: { message: "Can you add a test?" } },
    ]);
    await user.type(message(), "What changed?");
    expect(button("Recipient: Side chat")).toBeTruthy();
  });

  it("keeps an empty private draft when the agent starts and a decision opens", async () => {
    const app = await open("before_building");
    await app.user.click(button(/^Recipient:/));
    await app.user.click(screen.getByRole("menuitemradio", { name: "Side chat" }));
    await moves(app, "scope_asked");
    expect(button("Recipient: Side chat")).toBeTruthy();
    await app.user.type(message(), "Explain the risk.");
    await app.user.keyboard("{Control>}{Enter}{/Control}");
    expect(app.daemon.sent.map(({ method }) => method)).toEqual(["side_chat.ask"]);
  });

  it("restores the recipient of an empty draft for the second agent after a reload", async () => {
    const { user, daemon } = await open("building");
    await user.click(button(/^Recipient:/));
    await user.click(screen.getByRole("menuitemradio", { name: "To overflow · builder" }));
    await user.click(button(/^Recipient:/));
    await user.click(screen.getByRole("menuitemradio", { name: "Side chat" }));
    cleanup();
    renderRunApp(daemon, RUN_ADDRESS);
    await settle();
    expect(button("Recipient: Side chat")).toBeTruthy();
    await user.type(message(), "Explain the risks.");
    await user.keyboard("{Control>}{Enter}{/Control}");
    expect(daemon.sent.map(({ method }) => method)).toEqual(["side_chat.ask"]);
    expect(button("Recipient: To overflow · builder")).toBeTruthy();
  });

  it("sends to another chosen agent without redirecting the first private draft", async () => {
    const { user, daemon } = await open("building");
    await user.click(button(/^Recipient:/));
    await user.click(screen.getByRole("menuitemradio", { name: "Side chat" }));
    await user.type(message(), "Explain the change.");
    await user.click(button(/^Recipient:/));
    await user.click(screen.getByRole("menuitemradio", { name: "To overflow · builder" }));
    await user.type(message(), "Can you add a test?");
    await user.keyboard("{Control>}{Enter}{/Control}");
    expect(daemon.sent).toMatchObject([
      { method: "session.steer", params: { session_id: "01J000000000000000000S0VER" } },
    ]);
    await user.click(button(/^Recipient:/));
    await user.click(screen.getByRole("menuitemradio", { name: "To cap · builder" }));
    expect(message().value).toBe("Explain the change.");
    expect(button("Recipient: Side chat")).toBeTruthy();
  });

  it("keeps an existing question out of the run if the side chat stops answering", async () => {
    const { user, daemon } = await open("building");
    await user.type(message(), "What did it cost?");
    await user.click(button("Side chat"));
    await act(async () => daemon.chatIs("unavailable"));
    await settle();
    expect(screen.getByText(/Nothing here answers questions/)).toBeTruthy();
    await user.click(button("Recipient: Side chat"));
    expect(screen.queryByRole("menuitem", { name: "Interrupt turn…" })).toBeNull();
    await user.keyboard("{Escape}");
    await settle();
    await user.click(message());
    await user.keyboard("{Control>}{Enter}{/Control}");
    expect(daemon.sent).toEqual([]);
    expect((document.getElementById("run-question") as HTMLTextAreaElement).value).toBe(
      "What did it cost?",
    );
  });

  it("stays where they read when something over it grows or the box takes more room", async () => {
    await open("building");
    await scrollTo(ROW * 1.5);
    const before = Layout.under("step:plan:1");
    layout.heights.set("entry-request", ROW * 2);
    await layout.changed();
    expect(Layout.under("step:plan:1")).toBe(before);
    layout.pane = ROW / 2;
    await layout.changed();
    expect(Layout.under("step:plan:1")).toBe(before);
  });

  it("stays where they read when the thread gets shorter than what they see, and after", async () => {
    const app = await open("building");
    const last = await arrive(app);
    await scrollTo(ROW * 1.5);
    const before = Layout.under("step:plan:1");
    let { nextElementSibling: after } = document.getElementById("entry-step:plan:1") as Element;
    for (; after; after = after.nextElementSibling) layout.heights.set(after.id, 0);
    await layout.changed();
    expect(Layout.under("step:plan:1")).toBe(before);
    layout.heights.set(`entry-${last}`, ROW * 4);
    await layout.changed();
    expect(Layout.under("step:plan:1")).toBe(before);
    await arrive(app);
    expect(Layout.under("step:plan:1")).toBe(before);
  });

  it("counts as new only what comes under the room that a shorter thread leaves", async () => {
    const app = await open("building");
    await scrollTo(ROW * 1.5);
    let { nextElementSibling: after } = document.getElementById("entry-step:plan:1") as Element;
    for (; after; after = after.nextElementSibling) layout.heights.set(after.id, 0);
    await layout.changed();
    layout.heights.set(`entry-arrived:${app.daemon.at.run.revision + 1}`, ROW / 4);
    await arrive(app);
    expect(screen.queryByRole("button", { name: /new$/ })).toBeNull();
    await arrive(app);
    expect(button("1 new")).toBeTruthy();
  });

  it("keeps open the step they read when it ends, until they go back to the end", async () => {
    const app = await open("planning");
    const step = () =>
      document
        .querySelector("#entry-step\\:plan\\:1 [aria-expanded]")
        ?.getAttribute("aria-expanded");
    expect(step()).toBe("true");
    layout.heights.set("entry-step:plan:1", ROW * 3);
    await layout.changed();
    await scrollTo(ROW);
    await moves(app, "plan_gate");
    await layout.changed();
    expect(step()).toBe("true");
    await app.user.click(button(/new$/));
    await act(async () => app.daemon.loses());
    await passes(5_000);
    await settle();
    expect(step()).toBe("true");
    await arrive(app);
    expect(step()).toBe("false");
  });

  it("keeps the plan they read when another round replaces it, until they follow the end", async () => {
    const app = await open("plan_gate");
    const { thread: told } = app.daemon.at;
    const isOpen = () =>
      document.querySelector("#entry-plan\\:plan\\:1 .plan-card[data-line=false]") !== null;
    expect(isOpen()).toBe(true);
    await scrollTo(ROW);
    told.entries = told.entries.map((row) =>
      row.body.kind === "plan"
        ? { ...row, body: { ...row.body, card: { ...row.body.card, standing: "replaced" } } }
        : row,
    );
    await arrive(app);
    expect(isOpen()).toBe(true);
    await app.user.click(button("1 new"));
    await arrive(app);
    expect(isOpen()).toBe(false);
  });

  it("closes the step that ends while they follow it", async () => {
    const app = await open("planning");
    const row = () => document.querySelector("#entry-step\\:plan\\:1 [aria-expanded]");
    expect(row()?.getAttribute("aria-expanded")).toBe("true");
    await moves(app, "plan_gate");
    expect(row()?.getAttribute("aria-expanded")).toBe("false");
  });

  it("stays under the hand that closes the last row", async () => {
    const app = await open("planning");
    layout.heights.set("entry-step:plan:1", ROW * 3);
    await layout.changed();
    const row = within(thread()).getByRole("button", { name: /plan/ });
    await scrollTo(ROW * 1.5);
    const before = Layout.under("step:plan:1");
    const closes = () => layout.heights.set("entry-step:plan:1", ROW / 4);
    document.addEventListener("click", closes, { once: true });
    await app.user.click(row);
    await passes(FRAME);
    await layout.changed();
    expect(row.getAttribute("aria-expanded")).toBe("false");
    expect(Layout.under("step:plan:1")).toBe(before);
  });

  it("stays under the hand that opens a row", async () => {
    const app = await open("building");
    await scrollTo(ROW * 0.5);
    const row = within(thread()).getByRole("button", { name: /^done plan|plan/ });
    const before = Layout.under("step:plan:1");
    layout.heights.set("entry-step:plan:1", ROW * 2);
    await app.user.click(row);
    await layout.changed();
    expect(row.getAttribute("aria-expanded")).toBe("true");
    expect(Layout.under("step:plan:1")).toBe(before);
  });

  it("counts as new what comes, and nothing of a row they open at the end", async () => {
    const app = await open("building", { pane: ROW * 1.5 });
    expect(underTheFold()).toBe(0);
    const row = within(thread()).getByRole("button", { name: /^done plan|plan/ });
    layout.heights.set("entry-step:plan:1", ROW * 5);
    await app.user.click(row);
    await passes(FRAME);
    await layout.changed();
    expect(underTheFold()).toBeGreaterThan(ROW);
    expect(screen.queryByRole("button", { name: /new$/ })).toBeNull();
    await arrive(app);
    expect(button("1 new")).toBeTruthy();
  });

  describe("with a daemon that is slow to read what an agent said", () => {
    const daemonAt = (moment: string) => {
      const daemon = new SlowToReadDaemon(moment);
      for (const { body } of daemon.at.thread.entries) {
        const [session] = body.kind === "step" ? body.sessions : [];
        if (session) daemon.voices.set(session, "tests_and_tells");
      }
      return daemon;
    };
    const said = (step: string) =>
      document.querySelectorAll(`[id="entry-${step}"] [data-row]`).length;
    const isRead = async (daemon: SlowToReadDaemon) => {
      await act(async () => daemon.hasRead());
      await settle();
      await layout.changed();
    };
    const isNew = () => screen.queryByRole("button", { name: /new$/ })?.textContent ?? "";
    const CAPPING = "step:build:cap";
    const [prose, call] = named(SCRIPT.voices, "reads_then_tests").items as [Said, Said];
    const command = call.tool_call as NonNullable<Said["tool_call"]>;
    const says = (seq: number, text: string): Said => ({ ...prose, seq, first_seq: seq, text });
    const runs = (seq: number, id: number, kind: string): Said => ({
      ...call,
      ...{ seq, first_seq: seq, kind },
      tool_call: { ...command, id },
    });
    const grows = async () => {
      const row = `entry-${CAPPING}`;
      layout.heights.set(row, (layout.heights.get(row) ?? ROW) + ROW);
      await layout.changed();
    };
    /** The agent of `cap` says `message` now. */
    const hears = async (daemon: SlowToReadDaemon, message: Said) => {
      const { id } = daemon.at.run;
      const heard = { kind: "run_voice", topic: `run:${id}/voice`, run_id: id, message };
      await act(async () => daemon.push(heard as SubscriptionEvent));
      await grows();
    };
    const turnsOver = async ({ user }: Opened, name: RegExp) => {
      const row = document.getElementById(`entry-${CAPPING}`) as HTMLElement;
      await user.click(within(row).getByRole("button", { name }));
      await passes(FRAME);
      await settle();
    };
    const opensThePlan = async ({ user }: Opened) => {
      const line = document.querySelector("#entry-step\\:plan\\:1 [aria-expanded]");
      await user.click(line as Element);
      await passes(FRAME);
    };

    it("counts nothing of a row that they opened", async () => {
      const daemon = daemonAt("building");
      const app = await open("building", { pane: ROW * 1.5, daemon });
      await scrollTo(0);
      await opensThePlan(app);
      expect(said("step:plan:1")).toBe(0);
      await isRead(daemon);
      expect([said("step:plan:1"), isNew()]).toEqual([3, ""]);
    });

    it("counts what an agent at work says next, and nothing of what it had said", async () => {
      const daemon = daemonAt("building");
      const app = await open("building", { pane: ROW * 1.5, daemon });
      await scrollTo(0);
      expect(said(CAPPING)).toBe(0);
      await isRead(daemon);
      expect([said(CAPPING), isNew()]).toEqual([3, ""]);

      await turnsOver(app, /^Show what it said before/);
      await grows();
      expect([said(CAPPING), isNew()]).toEqual([4, ""]);

      await hears(daemon, says(40, "The cap holds."));
      expect([said(CAPPING), isNew()]).toEqual([5, "1 new"]);
    });

    it("counts each thing once that an agent says which had said nothing", async () => {
      const daemon = new SlowToReadDaemon("building");
      const app = await open("building", { pane: ROW * 1.5, daemon });
      await isRead(daemon);
      await scrollTo(0);
      for (const [message, isSaid] of [
        [says(1, "I read "), "1 new"],
        [says(2, "the policy."), "1 new"],
        [runs(3, 1, "tool_started"), "2 new"],
        [runs(4, 1, "tool_finished"), "2 new"],
        [says(5, "The cap holds."), "3 new"],
      ] as const) {
        await hears(daemon, message);
        expect([message.seq, isNew()]).toEqual([message.seq, isSaid]);
      }
      await moves(app, "capping_on_opus_4_8");
      await grows();
      expect(isNew()).toBe("4 new");
    });

    it("counts nothing of what an agent said while its row was closed", async () => {
      const daemon = new SlowToReadDaemon("building");
      daemon.said = [says(1, "I read the policy.")];
      const app = await open("building", { pane: ROW * 1.5, daemon });
      await isRead(daemon);
      await scrollTo(0);
      await turnsOver(app, /cap/);
      expect(said(CAPPING)).toBe(0);
      daemon.said = [...daemon.said, runs(2, 1, "tool_finished"), says(3, "The cap")];
      await turnsOver(app, /cap/);
      await grows();
      expect([said(CAPPING), isNew()]).toEqual([3, ""]);
    });

    it("leaves tools as they had them once the first one ends, which is no news", async () => {
      const daemon = new SlowToReadDaemon("building");
      daemon.said = [1, 2].map((id) => runs(id, id, "tool_started"));
      daemon.said.push(runs(3, 2, "tool_finished"));
      const app = await open("building", { pane: ROW * 1.5, daemon });
      await isRead(daemon);
      await scrollTo(0);
      const tools = () => [button(/^2 tools/).getAttribute("aria-expanded"), isNew()];
      expect(tools()).toEqual(["true", ""]);
      await turnsOver(app, /^2 tools/);
      expect(tools()).toEqual(["false", ""]);
      await hears(daemon, runs(4, 1, "tool_finished"));
      expect(tools()).toEqual(["false", ""]);
    });

    it("keeps in sight the line of what they open at the end", async () => {
      const daemon = daemonAt("plan_gate");
      const app = await open("plan_gate", { pane: ROW * 3.5, daemon });
      expect([underTheFold(), Layout.under("step:plan:1")]).toEqual([0, ROW / 2]);
      await opensThePlan(app);
      layout.heights.set("entry-step:plan:1", ROW * 5);
      await isRead(daemon);
      expect(Layout.under("step:plan:1")).toBe(GAP);
    });
  });

  it("stays while they answer: neither the confirmation nor an answer to it moves it", async () => {
    const app = await open("plan_gate");
    const before = Layout.under("plan:plan:1");
    await app.user.click(button(/^Approve plan/));
    await settle();
    expect(confirmation()).toBeTruthy();
    expect(Layout.under("plan:plan:1")).toBe(before);
    await app.user.click(button("Back"));
    expect(Layout.under("plan:plan:1")).toBe(before);
  });

  it("keeps the draft while the reader visits an earlier step and returns to the latest row", async () => {
    const app = await open("building");
    const stops: RouteStop[] = [
      { node: "plan", label: "plan", kind: "agent", standing: { kind: "done" } },
      { node: "build", label: "build", kind: "agent", standing: { kind: "running" } },
      { node: "ship", label: "ship", kind: "gate", standing: { kind: "ahead" } },
    ];
    app.daemon.at.run.route.stops = stops;
    await arrive(app);
    await app.user.type(message(), "Check attempt 64.");
    const rail = screen.getByRole("list", { name: "Steps" });
    expect(within(rail).getAllByRole("button")).toHaveLength(2);
    await app.user.click(within(rail).getByRole("button", { name: /plan/ }));
    const entry = document.getElementById("entry-step:plan:1");
    expect(document.activeElement).toBe(entry);
    expect(Layout.under("step:plan:1")).toBe(GAP);
    expect(entry?.querySelector("[aria-expanded]")?.getAttribute("aria-expanded")).toBe("true");
    await app.user.click(within(rail).getByRole("button", { name: /build/ }));
    expect(document.activeElement?.id).toBe("entry-step:build:overflow");
    expect(message().value).toBe("Check attempt 64.");
    expect(app.daemon.sent).toEqual([]);
  });

  it("sends answers forward to the step that asked the questions", async () => {
    await open("questions");
    expect(button(/Send answers.*goes to plan/)).toBeTruthy();
  });

  it("keeps the chosen route's name when a plan has two ways back", async () => {
    const daemon = new RunDaemon("plan_gate");
    const menu = daemon.at.decisions[0]?.menu;
    const adjust = menu?.find((entry) => entry.option === "adjust");
    if (!menu || !adjust) throw new Error("the plan has no way back");
    menu.push({ ...adjust, option: "restart", label: "Start over" });
    const { user } = await open("plan_gate", { daemon });
    await user.type(message(), "Cover the overflow.");
    expect(button(/Adjust plan with this note.*returns to plan/)).toBeTruthy();
    await user.click(button(/Start over with this note.*returns to plan/));
    expect(confirmation()?.textContent).toContain("Confirm: Start over");
    expect(button("Start over")).toBeTruthy();
  });

  it("names the way forward and the way back before a plan is signed", async () => {
    const { user, daemon } = await open("plan_gate");
    expect(button(/Adjust plan.*returns to plan/)).toBeTruthy();
    await user.click(button(/Approve plan.*goes to build/));
    expect(confirmation()).toBeTruthy();
    await user.click(button("Back"));
    await user.type(message(), "Cover the overflow.");
    await user.click(button(/Request changes.*returns to plan/));
    expect(confirmation()?.textContent).toContain("Goes back to plan.");
    expect(daemon.sent).toMatchObject([
      { method: "decision.get", params: { text: "Cover the overflow." } },
    ]);
    await user.click(button("Back"));
    expect(message().value).toBe("Cover the overflow.");
  });
});

describe("what an address opens", () => {
  it("is the decision it names, in the box and at its place of the thread", async () => {
    await open("failed_and_scope_asked", { at: `${RUN_ADDRESS}/decisions/${SCOPE}` });
    expect(screen.getByRole("heading", { name: "Let step 2 change src/clock.rs?" })).toBeTruthy();
    expect(Layout.under("decision:scope")).toBeLessThanOrEqual(GAP);
  });

  it("counts nothing as new when it starts over the end of the thread", async () => {
    await open("failed_and_scope_asked", {
      at: `${RUN_ADDRESS}/decisions/${SCOPE}`,
      pane: ROW / 2,
    });
    await layout.changed();
    expect(underTheFold()).toBeGreaterThan(ROW / 4);
    expect(screen.queryByRole("button", { name: /new$/ })).toBeNull();
  });

  it("is another decision when another address comes, on the same page", async () => {
    const app = await open("failed_and_scope_asked");
    const failure = "tests failed. How should the run go on?";
    expect(screen.getByRole("heading", { name: failure })).toBeTruthy();
    await app.user.type(message(), "Count them too.");
    await act(() => app.router.navigate({ to: `${RUN_ADDRESS}/decisions/${SCOPE}` as never }));
    await settle();
    expect(screen.getByRole("heading", { name: "Let step 2 change src/clock.rs?" })).toBeTruthy();
    // What was written for the failure stays with the failure.
    expect(message().value).toBe("");
  });

  it.each([
    ["place=step:cap", "1. Cap the delay at one minute"],
    ["place=file:src/retry.rs&lines=8", "src/retry.rs"],
    ["place=proofs", "How each change is checked"],
    ["place=touches", "What it touches"],
    ["place=cost", "Cost"],
    ["place=sources", "Where this plan comes from"],
    ["record=usage", "Record"],
    ["record=receipt", "Record"],
  ])("is the evidence %s names", async (search, title) => {
    await open("plan_gate", { at: `${RUN_ADDRESS}?${search}` });
    await paneIsRead();
    expect(within(evidence() as HTMLElement).getByRole("heading", { level: 2 }).textContent).toBe(
      title,
    );
  });

  it("follows what the person opens and closes, so a reload shows the same", async () => {
    const app = await open("plan_gate");
    await app.user.click(button(/Cap the delay at one minute/));
    await settle();
    expect(app.router.state.location.search).toMatchObject({ place: "step:cap" });
    await app.user.click(within(evidence() as HTMLElement).getByRole("button", { name: "Close" }));
    await settle();
    expect(app.router.state.location.search).toEqual({});
  });

  it("is the form that raises the limit, once, for who may raise it", async () => {
    const app = await open("spending", { at: `${RUN_ADDRESS}?raise=limit` });
    expect(document.activeElement).toBe(confirmation());
    const asked = app.daemon.next(({ method }) => method === "run.grant_preview");
    await act(async () => asked.answer(named(SCRIPT.previews, "of_the_cost")));
    await settle();
    expect(screen.getByRole("radiogroup", { name: "Amount to add" })).toBeTruthy();
    // The address forgets it, so a reload shows the run and not the form again.
    expect(app.router.state.location.search).toEqual({});
    await app.user.keyboard("{Escape}");
    expect(confirmation()).toBeNull();
  });

  it("is the run alone for who may not raise its limit", async () => {
    const app = await open("spending", {
      at: `${RUN_ADDRESS}?raise=limit`,
      daemon: new RunDaemon("spending", "viewer"),
    });
    expect(confirmation()).toBeNull();
    expect(button(/^Used \$22\.31 of \$25/)).toBeTruthy();
    expect(app.router.state.location.search).toEqual({});
  });
});

describe("what the run uses", () => {
  it("has a name that starts with the words of its meter, for who says them to press it", async () => {
    const daemon = new RunDaemon("spending");
    daemon.at.run.usage.meter = meterOf("mixed");
    await open("spending", { daemon });
    const meter = document.getElementById("run-usage-button") as HTMLElement;
    expect(meter.querySelector(".usage-amounts")?.textContent).toBe("$16.75 + 2.10M tokens");
    expect(meter.getAttribute("aria-label")).toBe(
      "Used $16.75 + 2.10M tokens, $16.75 and 2.10M tokens with no price",
    );
  });

  it("shows how an amount is written to who may not see the one it proposes", async () => {
    await open("cost_reached_with_no_prices");
    const amount = screen.getByRole("textbox", { name: "Amount to add" }) as HTMLInputElement;
    expect([amount.value, amount.placeholder]).toEqual(["", "$5"]);
  });
});

describe("where the focus goes", () => {
  it("is the evidence that opens, and its opener when it closes", async () => {
    const app = await open("plan_gate");
    const opener = button(/Cap the delay at one minute/);
    await app.user.click(opener);
    expect(document.activeElement?.id).toBe("run-close-evidence");
    await app.user.keyboard("{Escape}");
    expect(evidence()).toBeNull();
    expect(document.activeElement).toBe(opener);
  });

  it("is the confirmation that opens, and the text it came from when it closes", async () => {
    const app = await open("plan_gate");
    await app.user.click(button(/^Approve plan/));
    expect(document.activeElement).toBe(confirmation());
    await app.user.keyboard("{Escape}");
    expect(confirmation()).toBeNull();
    expect(document.activeElement).toBe(message());
  });

  it("is nobody's to take when the daemon answers", async () => {
    const app = await open("plan_gate");
    const opener = button(/Cap the delay at one minute/);
    opener.focus();
    await moves(app, "plan_gate_noted_by_leo");
    await moves(app, "before_building");
    expect(document.activeElement?.tagName).not.toBe("TEXTAREA");
  });
});

describe("the picker of the model a stopped run goes on with", () => {
  const pill = () => screen.getByRole("button", { name: /^Model: /, hidden: true });
  const picker = () => screen.queryByRole("dialog", { name: "Model" });

  it.each(["stopped", "out_of_quota"])("is not there for who only reads, at %s", async (moment) => {
    const daemon = new RunDaemon(moment, "viewer");
    // The daemon names nobody to write to for a person who may neither answer nor start a run.
    daemon.at.thread.addressees = [];
    await open(moment, { daemon });
    expect(document.querySelector(".run-foot")?.textContent).toMatch(/^You can read this run\./);
    const goesOn = /^(Model: |Resume|Retry|Continue)/;
    expect(screen.queryByRole("button", { name: goesOn, hidden: true })).toBeNull();
  });

  it("closes first with Escape, and gives the focus back to its pill", async () => {
    const app = await open("stopped");
    await app.user.click(button("More actions"));
    await app.user.click(screen.getByRole("menuitem", { name: "Record" }));
    await settle();
    expect(evidence()).toBeTruthy();
    await app.user.click(pill());
    expect(picker()?.contains(document.activeElement)).toBe(true);
    await app.user.keyboard("{Escape}");
    await settle();
    expect([picker(), evidence() !== null]).toEqual([null, true]);
    expect(document.activeElement).toBe(pill());
    await app.user.keyboard("{Escape}");
    expect(evidence()).toBeNull();
  });

  it("leads to another model with the keyboard alone, and stays open while a pick adds a button", async () => {
    const app = await open("stopped");
    const press = async (keys: string) => {
      await app.user.keyboard(keys);
      await settle();
    };
    const goesOn = () => screen.queryByRole("button", { name: "Continue", hidden: true });
    pill().focus();
    await press("{Enter}");
    const opened = picker();
    expect([opened !== null, goesOn()]).toEqual([true, null]);
    await press("{ArrowDown}");
    expect(goesOn()).toBeTruthy();
    expect(picker(), "it is the same one").toBe(opened);
    expect(document.activeElement?.getAttribute("aria-checked")).toBe("true");
    await press("{Enter}");
    expect(picker()).toBeNull();
    expect(document.activeElement).toBe(pill());
    await app.user.tab();
    expect(document.activeElement).toBe(goesOn());
    await press("{Enter}");
    expect(confirmation()).toBeTruthy();
    expect(app.daemon.sent, "nothing goes out before it is signed").toEqual([]);
  });

  it("closes when the person presses anywhere else in the box, and that press lands", async () => {
    const app = await open("stopped");
    await app.user.click(pill());
    expect(picker()).toBeTruthy();
    await app.user.click(message());
    await settle();
    expect(picker()).toBeNull();
    expect(document.activeElement).toBe(message());
    await app.user.click(pill());
    await app.user.click(button("Resume"));
    await settle();
    expect([picker(), confirmation() !== null]).toEqual([null, true]);
    expect(document.activeElement).toBe(confirmation());
  });
});

describe("one thing at a time where the page is narrow", () => {
  it("closes the side chat when the evidence opens, and both when a place is quoted", async () => {
    const app = await open("plan_gate", { byHand: true });
    await app.user.click(button("Side chat"));
    await settle();
    expect(sideChat()).toBeTruthy();
    await act(() => app.router.navigate({ to: RUN_ADDRESS as never, search: {} as never }));
    await app.user.click(
      within(sideChat() as HTMLElement).getByRole("button", { name: /Go to run/ }),
    );
    await app.user.click(button(/Cap the delay at one minute/));
    expect([evidence() !== null, sideChat()]).toEqual([true, null]);
    await paneIsRead();
    const [quote] = within(evidence() as HTMLElement).getAllByRole("button", { name: /^Quote in/ });
    await app.user.click(quote as HTMLElement);
    expect(evidence()).toBeNull();
    expect(document.activeElement).toBe(message());
  });

  it("brings the box into sight for the key that goes to it", async () => {
    const app = await open("plan_gate", { byHand: true });
    const { keyboard } = app.user;
    document.body.focus();
    await keyboard("[[");
    expect(evidence()).toBeTruthy();
    await keyboard("c");
    expect(evidence()).toBeNull();
    expect(document.activeElement).toBe(message());
    await app.user.click(button(/^Approve plan/));
    await keyboard("[[c");
    expect(evidence()).toBeNull();
    expect(document.activeElement).toBe(confirmation());
  });
});

describe("the keys", () => {
  it("returns focus to More actions when the reader closes the record", async () => {
    const { user } = await open("plan_gate");
    const more = button("More actions");
    more.focus();
    await user.keyboard("{Enter}");
    await user.click(screen.getByRole("menuitem", { name: "Record" }));
    await settle();
    expect(evidence()?.querySelector("h2")?.textContent).toBe("Record");
    await user.keyboard("{Escape}");
    await settle();
    expect(evidence()).toBeNull();
    expect(document.activeElement).toBe(more);
  });

  it("walk the places of the decision, open the record and the side chat, and go to the box", async () => {
    const app = await open("plan_gate");
    const { keyboard } = app.user;
    const shown = () => evidence()?.querySelector("h2")?.textContent;
    document.body.focus();
    await keyboard("j");
    expect(shown()).toBe("1. Cap the delay at one minute");
    await keyboard("j");
    expect(shown()).toBe("2. Stop the overflow at attempt 64");
    await keyboard("k");
    expect(shown()).toBe("1. Cap the delay at one minute");
    await settle();
    await keyboard("n");
    // Both steps were opened, so what is left to read is on the card itself.
    expect(document.activeElement?.id).toBe("plan:plan:1/block:choices");
    await keyboard("[[");
    expect(shown()).toBe("Record");
    await keyboard("[[");
    expect(shown()).toBeUndefined();
    await keyboard("c");
    expect(document.activeElement).toBe(message());
    (document.activeElement as HTMLElement).blur();
    await keyboard("a");
    expect(document.activeElement?.id).toBe("run-question");
  });

  it("are letters while a person writes, and nothing while they compose one", async () => {
    const app = await open("plan_gate");
    await app.user.click(message());
    await app.user.keyboard("jknca[[");
    expect(message().value).toBe("jknca[");
    expect([evidence(), sideChat()]).toEqual([null, null]);
    message().blur();
    const composes = new KeyboardEvent("keydown", { key: "j", bubbles: true, isComposing: true });
    await act(async () => document.body.dispatchEvent(composes));
    expect(evidence()).toBeNull();
  });

  it("press the main button with ⌘ Enter, once however long they are held", async () => {
    const app = await open("building");
    await app.user.type(message(), "Keep it private.");
    const held = (repeat: boolean) =>
      new KeyboardEvent("keydown", { key: "Enter", metaKey: true, bubbles: true, repeat });
    await act(async () => {
      message().dispatchEvent(held(false));
      message().dispatchEvent(held(true));
    });
    expect(app.daemon.sent.map(({ method }) => method)).toEqual(["session.steer"]);
  });

  it("sign nothing while they are held from before the confirmation could be read", async () => {
    const app = await open("failed");
    const press = (at: Element, init: KeyboardEventInit) =>
      act(async () => {
        const event = new KeyboardEvent("keydown", {
          key: "Enter",
          bubbles: true,
          cancelable: true,
          ...init,
        });
        // A browser presses the button that has the focus unless the page says no.
        const goesOn = at.dispatchEvent(event);
        if (goesOn && at instanceof HTMLButtonElement) at.click();
      });
    await press(document.body, { metaKey: true });
    expect(confirmation()).toBeTruthy();
    await passes(1_000);
    await press(document.body, { metaKey: true, repeat: true });
    const sign = within(confirmation() as HTMLElement).getByRole("button", { name: /^Retry/ });
    await press(sign, { repeat: true });
    expect(app.daemon.sent).toEqual([]);
    await press(sign, {});
    expect(app.daemon.sent.map(({ method }) => method)).toEqual(["decision.resolve"]);
  });

  it("close the innermost thing first with Escape", async () => {
    const app = await open("plan_gate");
    await app.user.click(button("Side chat"));
    await settle();
    await app.user.click(button(/Cap the delay at one minute/));
    await app.user.keyboard("{Escape}");
    expect([evidence(), sideChat() !== null]).toEqual([null, true]);
    await app.user.click(within(sideChat() as HTMLElement).getByRole("textbox"));
    await app.user.keyboard("{Escape}");
    expect(sideChat()).toBeNull();
  });
});

describe("how far the run goes by itself after the yes", () => {
  const opens = () => document.querySelector(".run-leeway > [role=button]") as HTMLElement;
  const ways = () => screen.queryByRole("radiogroup", { name: "Only for this plan" });
  const way = (name: string) => screen.getByRole<HTMLInputElement>("radio", { name });

  it("is changed with the keyboard alone, and closes with Escape before what was open", async () => {
    const app = await open("plan_gate");
    await app.user.click(button("More actions"));
    await app.user.click(screen.getByRole("menuitem", { name: "Record" }));
    await settle();
    expect(evidence()).toBeTruthy();
    opens().focus();
    await app.user.keyboard("{Enter}");
    expect(opens().getAttribute("aria-expanded")).toBe("true");
    expect(document.activeElement).toBe(opens());
    way("Go on and say so").focus();
    await app.user.keyboard("{ArrowDown}");
    expect([way("Always ask first").checked, ways() !== null], "a walk is no choice yet").toEqual([
      true,
      true,
    ]);
    await app.user.keyboard("{ArrowDown}");
    expect(document.activeElement).toBe(way("Stay inside the plan"));
    await app.user.keyboard("{Escape}");
    expect([ways(), evidence() !== null]).toEqual([null, true]);
    expect(document.activeElement).toBe(opens());
    expect(opens().textContent).toBe("on its own, inside the plan");
    await app.user.keyboard(" ");
    expect(way("Stay inside the plan").checked).toBe(true);
    await app.user.keyboard(" ");
    expect(ways()).toBeNull();
    await app.user.keyboard("{Escape}");
    expect(evidence()).toBeNull();
  });

  it("closes at a pick with the pointer, with the person on the words that say it", async () => {
    const app = await open("plan_gate");
    await app.user.click(opens());
    await app.user.click(way("Always ask first"));
    expect(ways()).toBeNull();
    expect(document.activeElement).toBe(opens());
    expect(opens().textContent).toBe("asks you before it goes outside the plan");
  });

  it("leaves in reach what the organization rules out, with its reason", async () => {
    const app = await open("plan_gate_with_a_floor");
    await app.user.click(opens());
    const out = way("Go on and say so");
    const why = document.getElementById(out.getAttribute("aria-describedby") ?? "");
    expect(why?.textContent).toMatch(/Here you can only be stricter\.$/);
    way("Ask first in some cases").focus();
    await app.user.keyboard("{ArrowUp}");
    expect([document.activeElement, out.checked]).toEqual([out, false]);
    await app.user.click(out);
    expect([ways() !== null, way("Ask first in some cases").checked]).toEqual([true, true]);
  });
});

describe("no act by accident", () => {
  it("signs what does not fit only after its last line was in sight", async () => {
    const app = await open("failed");
    const heights = { scrollHeight: 900, clientHeight: 300 };
    for (const [name, height] of Object.entries(heights)) {
      const others = Object.getOwnPropertyDescriptor(Element.prototype, name)?.get;
      vi.spyOn(Element.prototype, name as "scrollHeight", "get").mockImplementation(function (
        this: Element,
      ) {
        return this.classList.contains("run-to-sign") ? height : others?.call(this);
      });
    }
    await app.user.click(button(/^Retry/));
    await passes(1_000);
    const sign = () =>
      within(confirmation() as HTMLElement).getByRole("button", { name: /^Retry/ });
    expect(sign().getAttribute("aria-disabled")).toBe("true");
    expect(screen.getByText("Read to the last line before you sign.")).toBeTruthy();
    await app.user.click(sign());
    expect(app.daemon.sent).toEqual([]);

    const words = document.querySelector(".run-to-sign") as HTMLElement;
    await act(async () => {
      words.scrollTop = 600;
      words.dispatchEvent(new Event("scroll"));
    });
    await app.user.click(sign());
    expect(app.daemon.sent.map(({ method }) => method)).toEqual(["decision.resolve"]);
  });

  it("holds an answer of the daemon back until the press ends, so the press lands", async () => {
    const app = await open("plan_gate");
    const approve = button(/^Approve plan/);
    await app.user.pointer({ keys: "[MouseLeft>]", target: approve });
    await moves(app, "before_building");
    expect(button(/^Approve plan/)).toBe(approve);
    await app.user.pointer({ keys: "[/MouseLeft]" });
    await settle();
    expect(screen.queryByRole("button", { name: /^Approve plan/ })).toBeNull();
    expect(app.daemon.sent).toEqual([]);
  });
});

describe("what a person wrote", () => {
  it("is there after they go elsewhere, and after a reload", async () => {
    const app = await open("plan_gate");
    await app.user.type(message(), "Name the constant.");
    await app.user.click(screen.getByRole("link", { name: "Go elsewhere" }));
    await settle();
    await app.user.click(screen.getByRole("link", { name: "Open the run" }));
    await settle();
    expect(message().value).toBe("Name the constant.");
    cleanup();
    renderRunApp(app.daemon, RUN_ADDRESS);
    await settle();
    expect(message().value).toBe("Name the constant.");
  });

  it("is lost by itself when another version of Yunta kept it as this one does not read it", async () => {
    const app = await open("plan_gate");
    await app.user.type(message(), "Name the constant.");
    cleanup();
    for (const key of Object.keys(window.sessionStorage)) {
      window.sessionStorage.setItem(key, JSON.stringify({ drafts: {} }));
    }
    renderRunApp(app.daemon, RUN_ADDRESS);
    await settle();
    expect(message().value).toBe("");
  });

  it("is not in the window of another run", async () => {
    const app = await open("plan_gate");
    await app.user.type(message(), "Name the constant.");
    await act(() => app.router.navigate({ to: "/runs/01J00000000000000000RETRY2" as never }));
    await settle();
    expect(message().value).toBe("");
  });

  it("stays when the connection drops, says why nothing is sent, and goes on after", async () => {
    const app = await open("building");
    await app.user.type(message(), "Keep it private.");
    await act(async () => app.daemon.loses());
    await settle();
    expect(screen.getByText(/^Disconnected/, { selector: ".run-why *" })).toBeTruthy();
    expect(message().value).toBe("Keep it private.");
    app.daemon.at = { ...app.daemon.at, run: { ...app.daemon.at.run, revision: 99 } };
    await passes(5_000);
    await settle();
    expect(screen.queryByText(/^Disconnected/)).toBeNull();
    await app.user.click(button(/^Send/));
    expect(app.daemon.sent.map(({ method }) => method)).toEqual(["session.steer"]);
  });
});

describe("what goes on by itself", () => {
  it("paints only the row of the agent that speaks", async () => {
    const app = await open("building");
    const touched = new Set<Element>();
    const watch = new MutationObserver((changes) => {
      for (const { target } of changes) {
        const at = target instanceof Element ? target : target.parentElement;
        if (at) touched.add(at.closest(".run-entry") ?? at);
      }
    });
    watch.observe(document.body, { subtree: true, childList: true, characterData: true });
    const [page] = named(SCRIPT.voices, Object.keys(SCRIPT.voices)[1] ?? "").items;
    if (!page) throw new Error("the script has no voice");
    await act(async () => {
      app.daemon.push({
        kind: "run_voice",
        topic: `run:${app.daemon.at.run.id}/voice`,
        run_id: app.daemon.at.run.id,
        message: { ...page, session_id: CAP_AGENT, seq: 900 },
      } as never);
    });
    for (const change of watch.takeRecords()) {
      const at = change.target instanceof Element ? change.target : change.target.parentElement;
      if (at) touched.add(at.closest(".run-entry") ?? at);
    }
    watch.disconnect();
    expect([...touched].map(({ id }) => id)).toEqual(["entry-step:build:cap"]);
  });

  it("says each moment aloud once", async () => {
    const app = await open("building");
    const aloud = () => document.querySelector(".run-head [aria-live]");
    const said: string[] = [];
    const watch = new MutationObserver(() => said.push(aloud()?.textContent ?? ""));
    watch.observe(aloud() as Element, { subtree: true, childList: true, characterData: true });
    await moves(app, "building_on");
    await passes(5_000);
    await moves(app, "ship_gate");
    await passes(5_000);
    expect(said).toEqual(["The change is ready for you"]);
  });

  it("lets someone retry an unreadable thread or open its record without offering to send", async () => {
    const app = await open("ship_gate", { daemon: new ForgetfulDaemon("ship_gate") });
    const alert = within(thread()).getByRole("alert");
    expect(alert.textContent).toContain(
      "Could not read the run. Its workflow is gone. yunta status shows it.",
    );
    expect(screen.getAllByText(/Its workflow is gone/)).toHaveLength(1);
    expect(document.getElementById("run-message")).toBeNull();
    expect(button("Side chat")).toBeTruthy();

    app.daemon.reads.length = 0;
    app.daemon.holds = true;
    await app.user.click(within(alert).getByRole("button", { name: "Retry" }));
    expect(app.daemon.reads).toContain("run.thread");
    app.daemon.holds = false;
    app.daemon.answerReads();
    await settle();

    await app.user.click(button("More actions"));
    expect(screen.getByRole("menuitem", { name: "Record" })).toBeTruthy();
  });

  it("says once why nobody reads a message yet", async () => {
    await open("before_building");
    const why = "builder has not started yet";
    expect(screen.getAllByText(why, { ignore: "[hidden]" })).toHaveLength(1);
  });

  it("tells how to recover from a failure while it waits, and stops once it is answered", async () => {
    const opened = await open("failed");
    expect(screen.getByText("How to recover")).toBeTruthy();

    const at = structuredClone(opened.daemon.at);
    for (const { body } of at.thread.entries) {
      if (body.kind === "decision" && body.decision_kind === "failure") {
        body.state = { kind: "answered", answer: "Retry the checks", by: "you", notes: [] };
      }
    }
    at.run.decisions = [];
    at.run.revision += 1;
    at.thread.revision = at.run.revision;
    opened.daemon.at = at;
    await act(async () => opened.daemon.says(at));
    await settle();

    expect(screen.getByRole("region", { name: /failed/ })).toBeTruthy();
    expect(screen.queryByText("How to recover")).toBeNull();
  });

  it.each([
    ["Copy link", "Copy it from the address bar"],
    ["Copy run id", "Copy it from Record › Details"],
  ])("says in the menu that %s did it, or where to copy it from", async (item, elsewhere) => {
    const { user } = await open("building");
    const menu = async () => {
      await user.click(button("More actions"));
      return screen.getByRole("menuitem", { name: item });
    };
    await user.click(await menu());
    expect(await screen.findByRole("menuitem", { name: "Copied" })).toBeTruthy();
    expect(await navigator.clipboard.readText()).toBe(
      item === "Copy link" ? window.location.href : SCRIPT.run.id,
    );
    await user.keyboard("{Escape}");

    vi.spyOn(navigator, "clipboard", "get").mockReturnValue(undefined as never);
    await user.click(await menu());
    expect(await screen.findByRole("menuitem", { name: elsewhere })).toBeTruthy();
  });

  it.each([
    ["the project has it", "fragua", true],
    ["it comes from a pack, and the project is not the default one", "fragua/quick", false],
    ["the project lost it", "gone", false],
  ])("offers the editor when it can open the workflow: %s", async (_, workflow, opens) => {
    const daemon = new RunDaemon("building");
    daemon.at.run.workflow = workflow;
    const { user, router } = await open("building", { daemon });
    await user.click(button("More actions"));
    const item = screen.queryByRole("menuitem", { name: "Open workflow" });
    expect(item !== null).toBe(opens);
    if (!item) return;
    await user.click(item);
    expect(router.state.location.pathname).toBe("/editor/fragua");
  });

  it("gives the other screens no run back that was deleted while it was read", async () => {
    const { daemon, queries } = await open("building");
    const { id } = daemon.at.run;
    const shared = () => queries.getQueryData(queryKeys.run(id));
    expect(shared()).toBeTruthy();

    daemon.holds = true;
    await act(async () => {
      daemon.push({ kind: "resync_required", topic: "runs" } as SubscriptionEvent);
      daemon.push({ kind: "run_deleted", topic: "runs", run_id: id } as SubscriptionEvent);
    });
    await act(async () => daemon.answerReads());
    await settle();
    expect(shared()).toBeUndefined();
  });

  it("neither opens the side chat nor counts in it", async () => {
    const app = await open("building");
    const before = button("Side chat").textContent;
    await moves(app, "ship_gate");
    await moves(app, "delivered");
    expect(sideChat()).toBeNull();
    expect(button("Side chat").textContent).toBe(before);
  });

  it("surfaces opened-places failures in the box with Retry instead of swallowing them silently", async () => {
    const daemon = new RunDaemon("plan_gate");
    let failPlaces = true;
    const openedPlacesSpy = vi
      .spyOn(yuntaClient, "getOpenedPlaces")
      .mockImplementation(async () => {
        if (failPlaces) {
          throw new YuntaRpcError(
            {
              code: "unavailable",
              rule: "store_locked",
              problem: "Could not read opened places.",
              fix: "Retry shortly.",
            },
            503,
          );
        }
        return ["overview"];
      });

    const app = await open("plan_gate", { daemon });
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("Could not read opened places.");
    expect(openedPlacesSpy).toHaveBeenCalled();

    failPlaces = false;
    await app.user.click(button("Retry"));
    await settle();
    expect(screen.queryByText("Could not read opened places.")).toBeNull();
  });
});
