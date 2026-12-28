// @vitest-environment jsdom
// What opens beside the card of every plan the domain's own suite records, read word by word: each
// step, how it is checked, what the plan touches, what it costs and where it comes from.
//
// A field the daemon adds to a pane fails here until a painter says it.
//
// Reached by: `crates/testkit/data/plan_cards.json`, `crates/testkit/data/plans/`,
// `crates/domain/src/plan/`.

import { act, cleanup } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { PlanStep } from "../../../protocol/generated";
import { besideCard, CardDaemon, PANES } from "../plan/cardOnScreen";
import { plain, readOf, textsIn } from "../plan/wordsOnScreen";
import {
  Layout,
  offScreen,
  onScreen,
  paneIsRead,
  RUN_ADDRESS,
  renderRunApp,
  settle,
} from "../runWindowApp";

/** What only the plan itself says of a step, besides how it is checked. */
const OF_THE_PLAN = ["unproven", "invariants", "scope", "uses", "notes"] as const;

const provesOf = ({ criteria = [] }: PlanStep) => criteria.flatMap(({ proves }) => textsIn(proves));

beforeEach(() => vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true));
afterEach(() => {
  cleanup();
  offScreen();
});

it.each([...PANES])("says beside a card what the plan says: %s", async (name, panes) => {
  onScreen();
  new Layout();
  const daemon = new CardDaemon(name);
  const { router } = renderRunApp(daemon, RUN_ADDRESS);
  await settle();
  daemon.chatIsRead();
  await settle();
  const { plan } = besideCard(name);

  /** What the pane that `place` opens leaves unsaid of `texts`. */
  const unsaid = async (place: string, texts: readonly string[]) => {
    await act(() => router.navigate({ to: RUN_ADDRESS as never, search: { place } as never }));
    await paneIsRead();
    const read = readOf(document.querySelector(".run-side") as Element);
    return texts.filter((text) => !read.includes(text));
  };

  for (const pane of panes.steps) {
    const { id } = pane.step;
    const step = plan.steps.find((one) => one.id === id) as PlanStep;
    const says = [
      ...textsIn(pane),
      ...provesOf(step),
      ...OF_THE_PLAN.flatMap((of) => textsIn(step[of])),
    ];
    expect(await unsaid(`step:${id}`, says), `the step \`${id}\``).toEqual([]);
  }
  const proven = plan.steps.filter(({ criteria, unproven }) => criteria?.length || unproven);
  const checks = proven.flatMap((step) => [
    plain(step.title),
    ...provesOf(step),
    ...textsIn(step.unproven),
  ]);
  expect(await unsaid("proofs", checks), "how each change is checked").toEqual([]);
  expect(await unsaid("touches", textsIn(panes.touches)), "what it touches").toEqual([]);
  expect(await unsaid("cost", textsIn(panes.cost)), "what it costs").toEqual([]);
  expect(await unsaid("sources", textsIn(panes.sources)), "where it comes from").toEqual([]);
});
