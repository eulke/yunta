// @vitest-environment jsdom
// Two rounds of a plan on one page. Their parts have the same names, so what a person quotes, opens,
// reads and writes on one of them is of that one: nothing they do with the round they left counts
// for the one the run asks about now.
//
// Reached by: `crates/testkit/data/plan_cards.json`, `web/src/features/runs/runWindow.ts`,
// `web/src/features/runs/places.ts`.

import { cleanup, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { Layout, offScreen, onScreen, RUN_ADDRESS, renderRunApp, settle } from "../runWindowApp";
import { blockOnScreen, CardDaemon, FIRST_GATE, NEXT_ENTRY, PLAN_ENTRY } from "./cardOnScreen";

const ROUNDS = [PLAN_ENTRY, NEXT_ENTRY] as const;

async function open(at = RUN_ADDRESS) {
  onScreen();
  new Layout();
  const daemon = new CardDaemon("fix/proposed");
  daemon.isReplacedBy("fix/round-2");
  const app = renderRunApp(daemon, at);
  await settle();
  daemon.chatIsRead();
  await settle();
  const user = userEvent.setup({ delay: null });
  const press = async (element: HTMLElement) => {
    await user.click(element);
    await settle();
  };
  const keys = async (typed: string) => {
    await user.keyboard(typed);
    await settle();
  };
  return { daemon, press, keys, ...app };
}

/** Unfolds the round another one replaced. */
async function unfold({ press }: Awaited<ReturnType<typeof open>>) {
  await press(screen.getByRole("button", { name: /^Plan, round 1/ }));
}

const box = () => screen.getByRole("region", { name: "Write to the run" });
const notes = () => box().querySelectorAll(".run-note").length;
const firstStep = (entry: string) =>
  within(blockOnScreen("steps", entry)).getAllByRole("button", {
    name: /Cap the wait/,
  })[0] as HTMLElement;
const pane = () => document.querySelector(".run-side h2")?.textContent;

beforeEach(() => vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true));
afterEach(() => {
  cleanup();
  offScreen();
});

it("takes a part of the round it left as words that name that round", async () => {
  const app = await open();
  await unfold(app);
  const choice = blockOnScreen("choices").querySelector("[data-place='choice:limit']");
  const quote = () => within(choice as HTMLElement).getAllByRole("button", { name: /^Quote in/ });
  await app.press(quote()[0] as HTMLElement);
  expect(notes()).toBe(0);
  const text = within(box()).getByRole<HTMLTextAreaElement>("textbox");
  expect(text.value).toContain("> round 1, choice limit  One constant in the code");

  // The same choice of the round it asks about is a note on that choice.
  const now = blockOnScreen("choices", NEXT_ENTRY);
  await app.press(within(now).getAllByRole("button", { name: /^Prefer this/ })[0] as HTMLElement);
  expect(notes()).toBe(1);
  // It is a note on the new round alone.
  const old = within(blockOnScreen("choices")).getAllByRole("button");
  expect(old.map((button) => button.textContent)).not.toContain("In your note");
});

it("opens a step of either round, and reads only the one the run asks about", async () => {
  const app = await open();
  await unfold(app);
  const isOpen = () => ROUNDS.map((entry) => firstStep(entry).getAttribute("aria-current"));
  await app.press(firstStep(PLAN_ENTRY));
  expect(pane()).toBe("1. Cap the wait at 30 seconds");
  expect(isOpen()).toEqual(["true", null]);
  expect(app.daemon.opened).not.toContain("step:cap");
  await app.press(firstStep(NEXT_ENTRY));
  expect(pane()).toBe("1. Cap the wait at 30 seconds, then at 10 minutes");
  expect(isOpen()).toEqual([null, "true"]);
  expect(app.daemon.opened).toContain("step:cap");
});

it.each([
  ["the gate it asks at", "01J0000000000000000000P1AN", NEXT_ENTRY],
  ["the gate of the round it left", FIRST_GATE, PLAN_ENTRY],
])("goes to the card of %s from the address of one of its places", async (_, gate, entry) => {
  await open(`${RUN_ADDRESS}/decisions/${gate}?place=risks`);
  expect(document.activeElement).toBe(blockOnScreen("risks", entry));
});

it("goes to the round it asks about for what nobody read of it", async () => {
  const app = await open();
  await unfold(app);
  // The two steps of its decision open beside the thread, and what comes next is on the card.
  for (const _ of ["cap", "overflow", "choices"]) await app.keys("n");
  expect(document.activeElement).toBe(blockOnScreen("choices", NEXT_ENTRY));
});
