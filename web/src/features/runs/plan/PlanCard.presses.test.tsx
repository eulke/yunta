// @vitest-environment jsdom
// Every link of every recorded card, pressed: one that names a part goes there, one that names
// evidence opens it beside, and one that writes a note writes it on its place and takes it out with
// a second press. What a person wrote on the card goes with their answer, by the place it is on.
//
// Reached by: `crates/testkit/data/plan_cards.json`, `web/src/features/runs/runWindow.ts`.

import { act, cleanup, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { PlanBlock, PlanEvidence, PlanTarget, RunPlan } from "../../../protocol/generated";
import {
  Layout,
  offScreen,
  onScreen,
  passes,
  RUN_ADDRESS,
  renderRunApp,
  type Sight,
  settle,
} from "../runWindowApp";
import { decisionAt } from "../runWindowScript";
import { placeKey } from "./card";
import { BUILDING_ENTRY, besideCard, blockOnScreen, CARDS, CardDaemon } from "./cardOnScreen";

/** Longer than the page holds a confirmation it just painted, in milliseconds. */
const HELD = 400;

interface Pressed {
  /** What the thing a person presses says. */
  readonly says: string;
  readonly to: PlanTarget;
}

/** Everything in `value` that leads somewhere, in the order the card has it. */
function linksIn(value: unknown): Pressed[] {
  if (Array.isArray(value)) return value.flatMap(linksIn);
  if (value === null || typeof value !== "object") return [];
  const fields = value as Record<string, unknown>;
  if (isTarget(fields.to)) {
    return [{ says: String(fields.label ?? `${fields.what} ${fields.says}`), to: fields.to }];
  }
  const { evidence } = fields as { evidence?: PlanEvidence };
  const own: Pressed[] = evidence
    ? [{ says: String(fields.value ?? fields.checked), to: { kind: "evidence", evidence } }]
    : [];
  return [...own, ...Object.values(fields).flatMap(linksIn)];
}

function isTarget(to: unknown): to is PlanTarget {
  const kind = (to as PlanTarget | undefined)?.kind;
  return kind === "block" || kind === "evidence" || kind === "note";
}

const words = (element: Element | null) => (element?.textContent ?? "").replace(/\s+/g, " ").trim();
const plain = (text: string) => text.replaceAll("`", "");

let sight: Sight;

async function open(name: string, moment?: string) {
  sight = onScreen();
  new Layout();
  const daemon = new CardDaemon(name, moment);
  const app = renderRunApp(daemon, RUN_ADDRESS);
  await settle();
  daemon.chatIsRead();
  await settle();
  const user = userEvent.setup({ delay: null });
  const press = async (button: HTMLElement) => {
    await user.click(button);
    await settle();
  };
  return { daemon, user, press, read: besideCard(name), ...app };
}
type Opened = Awaited<ReturnType<typeof open>>;

/** The button of `block` that says `says`, the `nth` of the ones that say the same. */
function button(block: string, says: string, nth = 0): HTMLElement {
  const all = within(blockOnScreen(block)).getAllByRole("button");
  // The last line of a card is one thing to press, which ends with where it leads.
  const found = all.filter((one) => words(one).endsWith(plain(says)))[nth];
  if (!found) throw new Error(`\`${block}\` has nothing to press that says \`${says}\``);
  return found;
}

const box = () => screen.getByRole("region", { name: "Write to the run" });
const notes = () => [...box().querySelectorAll(".run-note")].map((note) => words(note));

/** The place an address names for what opens beside the card, and the name it opens under. */
function opens(evidence: PlanEvidence, { panes }: RunPlan): { place: string; title: string } {
  switch (evidence.kind) {
    case "step": {
      const pane = panes.steps.find(({ step }) => step.id === evidence.step);
      return { place: `step:${evidence.step}`, title: pane?.title ?? "" };
    }
    case "change":
      return { place: `file:${evidence.path}`, title: evidence.path };
    default:
      return {
        place: evidence.kind,
        title: evidence.kind === "cost" ? panes.cost.title : TITLES[evidence.kind],
      };
  }
}

const TITLES = {
  proofs: "How each change is checked",
  touches: "What it touches",
  sources: "Where this plan comes from",
} as const;

async function follows({ press, router, read }: Opened, block: string, link: Pressed, nth: number) {
  const { says, to } = link;
  const there = button(block, says, nth);
  await press(there);
  switch (to.kind) {
    case "evidence": {
      const { place, title } = opens(to.evidence, read);
      expect(router.state.location.search, says).toMatchObject({ place });
      expect(words(document.querySelector(".run-side h2")), says).toBe(plain(title));
      expect(words(document.querySelector(".run-side-body")), says).not.toBe("");
      break;
    }
    case "block": {
      const { activeElement: at } = document;
      expect(at?.closest(".plan-block"), says).toBe(blockOnScreen(to.block));
      if (to.place) expect((at as HTMLElement).dataset.place, says).toBe(placeKey(to.place));
      expect(at?.classList.contains("run-marked"), says).toBe(true);
      break;
    }
    case "note": {
      expect(words(there)).toBe("In your note");
      expect(notes(), says).toHaveLength(1);
      expect(notes()[0], says).toContain(plain(to.text));
      await press(there);
      expect(words(there)).toBe(says);
      expect(notes(), says).toEqual([]);
    }
  }
}

beforeEach(() => vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true));
afterEach(() => {
  cleanup();
  offScreen();
});

describe("a link of a card", () => {
  const cards = [...CARDS].filter(([, card]) => linksIn(card).length > 0);

  it.each(cards)("does what it says: %s", async (name, card) => {
    const app = await open(name);
    for (const { id, body } of card.blocks as readonly PlanBlock[]) {
      const seen = new Map<string, number>();
      for (const link of linksIn(body)) {
        const nth = seen.get(link.says) ?? 0;
        seen.set(link.says, nth + 1);
        await follows(app, id, link, nth);
      }
    }
  });

  it("is the number of a step everywhere, which opens that step", async () => {
    const { press, router } = await open("fix/proposed");
    const chips = within(blockOnScreen("risks")).getAllByRole("button", { name: /^Step \d$/ });
    await press(chips[0] as HTMLElement);
    expect(router.state.location.search).toMatchObject({ place: "step:cap" });
    expect(document.querySelector(".run-side h2")?.textContent).toBe(
      "1. Cap the wait at 30 seconds",
    );
  });
});

describe("what a person writes on a card", () => {
  it("goes with their answer, each note on its own place", async () => {
    const { daemon, press, user } = await open("fix/proposed");
    await press(button("choices", "Prefer this"));
    await press(button("limits", "Add it"));
    const choice = blockOnScreen("choices").querySelectorAll<HTMLElement>("[data-place]")[1];
    const [quote] = within(choice as HTMLElement).getAllByRole("button", { name: "Quote in note" });
    await press(quote as HTMLElement);
    await user.type(within(box()).getByRole("textbox"), "Ask me first.");
    await settle();
    await press(within(box()).getByRole("button", { name: /^Request changes/ }));
    // The page asks what the notes would do before it lets anybody sign.
    const asked = daemon.next(({ method }) => method === "decision.get");
    await act(async () => asked.answer(decisionAt(daemon.at, asked.params.decision_id)));
    // What it answers is held for a moment, for nobody to sign what they did not read.
    await passes(HELD);
    const confirmation = document.getElementById("run-confirmation") as HTMLElement;
    await press(within(confirmation).getByRole("checkbox"));
    await press(within(confirmation).getByRole("button", { name: /^Request changes/ }));

    const sent = daemon.resolved?.params;
    expect(sent?.option).toBe("adjust");
    expect(sent?.notes).toEqual([
      { part: { kind: "choice", id: "limit" }, text: "Prefer: A setting per customer" },
      {
        part: { kind: "left_out" },
        passage: { start: 1, end: 1 },
        text: "Add: Spreading the tries of different customers",
      },
      { part: { kind: "choice", id: "dead-address" }, text: "Ask me first." },
    ]);
  });

  it("tells an agent the words they selected of a place, when they selected some", async () => {
    const { daemon, press, user } = await open("fix/building", "building");
    const claim = blockOnScreen("claim", BUILDING_ENTRY).querySelector("[data-place]");
    const text = document
      .createTreeWalker(claim as Element, NodeFilter.SHOW_TEXT)
      .nextNode() as Text;
    act(() => document.getSelection()?.setBaseAndExtent(text, 3, text, 16));
    const [quote] = within(claim as HTMLElement).getAllByRole("button", { name: /^Quote in/ });
    await press(quote as HTMLElement);
    await user.type(within(box()).getByRole("textbox"), "Why this one?");
    await press(within(box()).getByRole("button", { name: "Recipient: Side chat" }));
    await press(screen.getByRole("menuitemradio", { name: "To cap · builder" }));
    await press(within(box()).getByRole("button", { name: /^Send/ }));
    const sent = daemon.next(({ method }) => method === "session.steer");
    expect(sent.params.message).toBe(`> the claim  ${text.data.slice(3, 16)}\nWhy this one?`);
  });
});

describe("the places of a card its decision asks about", () => {
  it("are read once they are in front of the person", async () => {
    const { daemon } = await open("fix/proposed");
    await sight.comes(blockOnScreen("choices"), false);
    await settle();
    expect(daemon.opened).not.toContain("choices");
    await sight.comes(blockOnScreen("choices"));
    await settle();
    expect(daemon.opened).toContain("choices");
  });
});
