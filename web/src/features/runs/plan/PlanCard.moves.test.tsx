// @vitest-environment jsdom
// A card that changes while a person reads it: what they read stays where it is, what they opened
// stays open, their keyboard stays where it was though the card loses that part, what did not change
// is not painted again, and a round that another one replaced folds into a line only once they are
// done with it.
//
// Reached by: `crates/testkit/data/plan_cards.json`, `web/src/features/runs/useSteadyScroll.ts`,
// `web/src/features/runs/liveRun.ts`.

import { act, cleanup, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { PlanCard } from "../../../protocol/generated";
import { Layout, offScreen, onScreen, RUN_ADDRESS, renderRunApp, settle } from "../runWindowApp";
import { blockId } from "./card";
import { blockOnScreen, CardDaemon, cardCalled, NEXT_ENTRY, PLAN_ENTRY } from "./cardOnScreen";

/** The height of a block, and of the pane, which shows less than two of them. */
const BLOCK = 200;
const PANE = 300;
/** How far into a block the person is. */
const INTO = 40;

let layout: Layout;

/** Gives every block of `card` in `entry` its height. */
function measure(card: PlanCard, entry = PLAN_ENTRY) {
  for (const { id } of card.blocks) layout.heights.set(blockId(entry, id), BLOCK);
}

async function open(name: string) {
  onScreen();
  layout = new Layout(PANE);
  const daemon = new CardDaemon(name);
  measure(daemon.card);
  const app = renderRunApp(daemon, RUN_ADDRESS);
  await settle();
  daemon.chatIsRead();
  await settle();
  return { daemon, user: userEvent.setup({ delay: null }), ...app };
}
type Opened = Awaited<ReturnType<typeof open>>;

async function goesOn({ daemon }: Opened, change: () => void) {
  await act(async () => daemon.goesOn(change));
  await settle();
  await layout.changed();
}

const pane = () => document.querySelector(".run-scroll") as HTMLElement;
const topOf = (block: string) => blockOnScreen(block).getBoundingClientRect().top;

/** The person scrolls until the top of the pane is `INTO` the block. */
async function reads(block: string) {
  await act(async () => {
    pane().scrollTop += topOf(block) + INTO - pane().getBoundingClientRect().top;
    pane().dispatchEvent(new Event("scroll"));
  });
}

beforeEach(() => vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true));
afterEach(() => {
  cleanup();
  offScreen();
});

it("keeps under the eye the part a person reads, though the card puts others before it", async () => {
  const app = await open("fix/proposed");
  await reads("risks");
  const before = topOf("risks");
  // The plan is approved: its steps come up to the beginning, and what to look at first goes.
  const building = cardCalled("fix/building");
  await goesOn(app, () => {
    app.daemon.card = building;
    measure(building);
    // The steps grow with how each one goes, by more than what goes from over them.
    layout.heights.set(blockId(PLAN_ENTRY, "steps"), BLOCK * 3);
  });
  expect(document.querySelector(".plan-card h2")?.textContent).toBe(building.title);
  expect(topOf("risks")).toBe(before);
});

it("keeps what a person opened and where their focus is when a step ends", async () => {
  const app = await open("fix/building");
  const row = blockOnScreen("steps").querySelectorAll("button")[1] as HTMLElement;
  await app.user.click(row);
  await settle();
  const proof = document.querySelector(".run-side details") as HTMLDetailsElement;
  proof.open = true;
  row.focus();
  await goesOn(app, () => {
    app.daemon.card = ended(app.daemon.card);
  });
  expect(blockOnScreen("steps").textContent).toContain("2 done");
  expect(document.activeElement).toBe(row);
  expect(document.querySelector(".run-side details")).toBe(proof);
  expect(proof.open).toBe(true);
});

it.each([
  // What to look at first goes with the yes.
  ["the part after it", "first", "See the other two ways", () => blockOnScreen("outcomes")],
  // The row of the link stays, with nothing more to add.
  [
    "its row",
    "limits",
    "Add it",
    () => blockOnScreen("limits").querySelector("[data-place='left_out@1']"),
  ],
])(
  "keeps the keyboard on %s when the card loses what had the focus",
  async (_, block, says, left) => {
    const app = await open("fix/proposed");
    const buttons = [...blockOnScreen(block).querySelectorAll("button")];
    const link = buttons.find(({ textContent }) => textContent?.includes(says));
    act(() => link?.focus());
    expect(document.activeElement).toBe(link);
    await goesOn(app, () => {
      app.daemon.card = cardCalled("fix/building");
    });
    expect(link?.isConnected).toBe(false);
    expect(document.activeElement).toBe(left());
  },
);

it("leaves the keyboard alone when somebody had left the card", async () => {
  const app = await open("fix/proposed");
  const [link] = blockOnScreen("first").querySelectorAll("button");
  act(() => link?.focus());
  act(() => link?.blur());
  await goesOn(app, () => {
    app.daemon.card = cardCalled("fix/building");
  });
  expect(document.activeElement).toBe(document.body);
});

it("marks the part a person went to until they move the thread by hand", async () => {
  const app = await open("fix/proposed");
  const index = screen.getByRole("navigation", { name: "Plan" });
  const marked = () => index.querySelector("[aria-current]")?.textContent;
  // What comes after this part is short, so the thread ends before it is at the top of the pane.
  for (const id of ["limits", "source"]) layout.heights.set(blockId(PLAN_ENTRY, id), 60);
  layout.heights.set("entry-decision:plan", 60);
  const isAtTheEnd = () =>
    act(async () => {
      pane().scrollTop = pane().scrollHeight;
      pane().dispatchEvent(new Event("scroll"));
    });
  await app.user.click(within(index).getByRole("button", { name: "Limits" }));
  await isAtTheEnd();
  expect(marked()).toBe("Limits");
  await isAtTheEnd();
  expect(marked()).toBe("Limits");
  await act(async () => pane().dispatchEvent(new WheelEvent("wheel", { deltaY: 1 })));
  await isAtTheEnd();
  expect(marked()).toBe("Risks");
});

it("paints the parts that changed and leaves every other one as it was", async () => {
  const app = await open("fix/building");
  const painted = new Set<string>();
  const watch = new MutationObserver((changes) => {
    for (const { target } of changes) {
      const element = target instanceof Element ? target : target.parentElement;
      painted.add(element?.closest(".plan-block")?.id ?? "the header");
    }
  });
  watch.observe(document.querySelector(".plan-card") as Element, {
    subtree: true,
    childList: true,
    characterData: true,
    attributes: true,
  });
  await goesOn(app, () => {});
  expect([...painted]).toEqual([]);
  await goesOn(app, () => {
    app.daemon.card = ended(app.daemon.card);
  });
  watch.disconnect();
  // How many steps are done is in the header.
  expect([...painted]).toEqual(["the header", blockId(PLAN_ENTRY, "steps")]);
});

it("leaves a replaced round open while a person reads it, and folds it into a line after", async () => {
  const app = await open("fix/proposed");
  await reads("outcomes");
  const before = topOf("outcomes");
  const isLine = () =>
    document.getElementById(`entry-${PLAN_ENTRY}`)?.querySelector("section")?.dataset.line;
  await goesOn(app, () => {
    app.daemon.isReplacedBy("fix/round-2");
    measure(cardCalled("fix/round-2"), NEXT_ENTRY);
  });
  expect([isLine(), topOf("outcomes")]).toEqual(["false", before]);

  // They go back to the end, where the new round is.
  await act(async () => {
    pane().scrollTop = pane().scrollHeight;
    pane().dispatchEvent(new Event("scroll"));
  });
  await goesOn(app, () => {});
  expect(isLine()).toBe("true");
  const line = document.getElementById(`entry-${PLAN_ENTRY}`)?.querySelector("button");
  expect(line?.textContent).toBe("Plan, round 1 · replaced by round 2");
  expect(line?.getAttribute("aria-expanded")).toBe("false");

  await app.user.click(line as HTMLElement);
  await settle();
  expect(isLine()).toBe("false");
  expect(blockOnScreen("claim").textContent).toContain(
    "No webhook retry waits more than 30 seconds",
  );
});

/** The card once its second step ends. */
function ended(card: PlanCard): PlanCard {
  const now = structuredClone(card);
  const steps = now.blocks.find(({ id }) => id === "steps")?.body as {
    rows: { kind: string; state?: string; step?: { number: number }; says?: string[] }[];
  };
  for (const row of steps.rows) {
    if (row.step?.number === 2) Object.assign(row, { state: "done", says: ["after 1"] });
  }
  return now;
}
