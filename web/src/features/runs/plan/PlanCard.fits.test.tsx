// @vitest-environment jsdom
// A plan with more of something than the recorded ones have: a place whose name its map has no room
// for, several things that go between the same two, more options than fit side by side, and an
// amount of nothing. Each of them is still said, apart from the others and in reach.
//
// Reached by: `crates/testkit/data/plan_cards.json`.

import { cleanup, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ChoiceView, Painted, StageView } from "../../../protocol/generated";
import { Layout, offScreen, onScreen, RUN_ADDRESS, renderRunApp, settle } from "../runWindowApp";
import { blockOnScreen, CardDaemon } from "./cardOnScreen";

type Drawn<K extends Painted["kind"]> = Extract<Painted, { kind: K }>;

/** Opens the card called `name` once `change` gave it more. */
async function open(name: string, change: (daemon: CardDaemon) => void) {
  onScreen();
  new Layout();
  const daemon = new CardDaemon(name);
  change(daemon);
  renderRunApp(daemon, RUN_ADDRESS);
  await settle();
}

/** The drawing of the card of `daemon`, for a test to change it. */
function drawingOf<K extends Painted["kind"]>(daemon: CardDaemon, kind: K): Drawn<K> {
  for (const { body } of daemon.card.blocks) {
    if (body.kind === "picture" && body.painted.kind === kind) return body.painted as Drawn<K>;
  }
  throw new Error(`the card draws no \`${kind}\``);
}

beforeEach(() => vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true));
afterEach(() => {
  cleanup();
  offScreen();
});

it("says in the rows of a trip the place whose name has no room on its map", async () => {
  await open("trip/proposed", (daemon) => {
    const city = drawingOf(daemon, "route").places.find(({ name }) => name === "City");
    if (city) city.label = null;
  });
  const block = blockOnScreen("picture");
  const rowOf = (what: string) => within(block).getByText(what).closest("dd")?.textContent;
  expect(within(block).queryByText("City")).toBeNull();
  expect(rowOf("The two teams present themselves")).toBe(
    "The two teams present themselves · City 2",
  );
  // The map says the name of this one, and the rows that go to the same place have its number.
  expect(rowOf("Land")).toBe("Land 1");
  expect(rowOf("The plan of the first month")).toBe("The plan of the first month · City 2");
});

it("draws no bar for an amount of nothing", async () => {
  let rows: Drawn<"amounts">["rows"] = [];
  await open("the drawing amounts-full", (daemon) => {
    rows = drawingOf(daemon, "amounts").rows;
  });
  const block = blockOnScreen("picture");
  const drawn = rows.map(({ what }) => {
    const row = within(block).getByText(what).closest("tr");
    return row?.querySelectorAll(".plan-pair > i").length;
  });
  const bars = rows.map((row) => [row.today_bar, row.after_bar].filter((bar) => bar > 0).length);
  expect(drawn).toEqual(bars);
  expect(new Set(bars)).toEqual(new Set([0, 1, 2]));
});

it("draws each thing that goes between the same places on a line of its own, and tells it apart", async () => {
  const ends = [
    { from: { kind: "place", at: 0 }, to: { kind: "place", at: 1 } },
    { from: { kind: "place", at: 1 }, to: { kind: "place", at: 0 } },
    { from: { kind: "place", at: 0 }, to: { kind: "place", at: 1 } },
  ] as const;
  await open("move/proposed", (daemon) => {
    const drawing = drawingOf(daemon, "stages");
    drawing.flows = ["copies", "compares", "announces"];
    const [stage] = drawing.stages as [StageView];
    const places = stage.places.map((place) => ({ ...place, is: "used" as const }));
    const flows = ends.map((end, flow) => ({ ...end, flow }));
    drawing.stages = [{ ...stage, places, flows }];
  });
  const block = blockOnScreen("picture");
  const arrows = [...block.querySelectorAll(".plan-moment .plan-arrow")];
  const heights = arrows.map((arrow) =>
    Number(/^M[\d.]+ ([\d.]+)L/.exec(arrow.querySelector("path")?.getAttribute("d") ?? "")?.[1]),
  );
  expect(heights).toHaveLength(ends.length);
  const [first = 0, second = 0, third = 0] = heights.sort((one, other) => one - other);
  // More than the head of an arrow, which is what would touch the next one.
  expect(Math.min(second - first, third - second)).toBeGreaterThan(6);

  const lookOf = (arrow: Element) =>
    [
      arrow.getAttribute("data-line"),
      arrow.querySelector("[data-head]")?.getAttribute("data-head"),
    ].join(" ");
  expect(new Set(arrows.map(lookOf)).size).toBe(ends.length);
  // The key says each one with the look it has in the drawing.
  const key = [...block.querySelectorAll(".plan-key .plan-arrow")].map(lookOf);
  expect(key).toEqual(arrows.map(lookOf));
});

it.each([
  [3, false],
  [6, true],
])("compares %i options side by side, and a keyboard scrolls them: %s", async (count, scrolls) => {
  let question = "";
  await open("shop/proposed", (daemon) => {
    const choices = daemon.card.blocks.flatMap(({ body }) =>
      body.kind === "choices" ? body.rows : [],
    );
    const choice = choices.find(({ compared_on: on }) => on.length > 0) as ChoiceView;
    question = choice.question;
    const [option] = choice.options.filter(({ picked }) => !picked);
    while (choice.options.length < count && option) {
      choice.options.push({ ...option, name: `Way ${choice.options.length + 1}` });
    }
  });
  const table = screen.getByRole("table", { name: question });
  expect(table.querySelectorAll("thead th")).toHaveLength(count);
  const region = screen.queryByRole("region", { name: question });
  expect(region?.contains(table) ?? false).toBe(scrolls);
  expect(region?.tabIndex ?? null).toBe(scrolls ? 0 : null);
});
