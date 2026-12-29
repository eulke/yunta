// @vitest-environment jsdom
// Every card and every drawing the daemon's own suite records, read on the page word by word: what
// the card says is there, in the order of its blocks, and nothing is there that the card did not
// say but the few words a screen may add.
//
// A field the daemon adds to the card fails here until a painter says it, or until it is named
// among the ones that are not for reading.
//
// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/`.

import { act, cleanup } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { PlanBlock } from "../../../protocol/generated";
import { Layout, offScreen, onScreen, RUN_ADDRESS, renderRunApp, settle } from "../runWindowApp";
import { blockOnScreen, CARDS, CardDaemon } from "./cardOnScreen";
import { readOf, saidByTheTitle, textsIn } from "./wordsOnScreen";

/** The same of a block with what it shows one at a time: every moment of a screen, one by one. */
async function readWhole(block: Element): Promise<string> {
  const read = [readOf(block)];
  for (const { length } = block.querySelectorAll(MOMENTS); read.length <= length; ) {
    await act(async () => block.querySelectorAll<HTMLElement>(MOMENTS)[read.length - 1]?.click());
    read.push(readOf(block));
  }
  return read.join("\n");
}

const MOMENTS = ".plan-cases > button";

/** The words a screen may add to a card, the longest first. */
const ADDED = [
  "Ask about this",
  "Quote in note",
  "In your note",
  "the plan takes it",
  "leaves a risk",
  "changed",
  "worse",
  "steps",
  "Step",
  "step",
  "done",
  "now",
];
/** The time that is left until a moment, by the clock of the reader. */
const LEFT = /\bin \d+ [smhd](?![a-z])|\bany moment\b/g;
/** What joins two texts in one line, or an arrow with what it goes from and to. */
const BETWEEN = /[\s·,.:→]+/g;

/** What `read` has besides `texts` and the words a screen may add. */
function besides(read: string, texts: readonly string[]): string {
  const known = [...new Set(texts)].filter(Boolean).sort((a, b) => b.length - a.length);
  const untimed = read.replace(LEFT, "\n");
  const rest = [...known, ...ADDED].reduce((left, text) => left.replaceAll(text, "\n"), untimed);
  return rest.replace(BETWEEN, " ").trim();
}

beforeEach(() => vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true));
afterEach(() => {
  cleanup();
  offScreen();
});

it.each([...CARDS])("says what the card says, and only that: %s", async (name, card) => {
  onScreen();
  new Layout();
  renderRunApp(new CardDaemon(name), RUN_ADDRESS);
  await settle();

  const blocks = card.blocks.map(({ id }) => blockOnScreen(id));
  const inOrder = [...document.querySelectorAll(".plan-block")];
  expect(inOrder).toEqual(blocks);

  const said = ({ index: _index, ...block }: PlanBlock) => textsIn(block);
  for (const [at, block] of card.blocks.entries()) {
    const read = await readWhole(blocks[at] as Element);
    const texts = said(block);
    expect(
      texts.filter((text) => !read.includes(text)),
      `what \`${block.id}\` leaves unsaid`,
    ).toEqual([]);
    expect(besides(read, texts), `what \`${block.id}\` says by itself`).toBe("");
  }

  const header = document.querySelector(".plan-card > header") as Element;
  const names = card.blocks.flatMap(({ index }) => index ?? []);
  expect([...header.querySelectorAll("nav button")].map((name) => name.textContent)).toEqual(names);
  const says = saidByTheTitle(card);
  expect(besides(readOf(header), [card.title, says, ...names])).toBe("");
  expect(readOf(header)).toContain(says);
});

it("strikes what a result would have been, and nothing that is still true", async () => {
  onScreen();
  new Layout();
  renderRunApp(new CardDaemon("move/stopped"), RUN_ADDRESS);
  await settle();

  const struck = blockOnScreen("outcomes").querySelectorAll("s");
  expect([...struck].map((one) => one.textContent)).toEqual(["about 1 h 50 min", "177 GB"]);
});
