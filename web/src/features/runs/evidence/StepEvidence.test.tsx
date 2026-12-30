// @vitest-environment jsdom
// A person points at what a step of a plan changes, to take it to their note or to ask about it, and
// finds again what they and others left there. The lines of a file count through every change the
// step makes to it, and words with no code are pointed at like a line.
//
// Reached by: `crates/testkit/data/plan_cards.json`, `crates/domain/src/plan/files.rs`.

import { cleanup, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { NoteView } from "../../../protocol/generated";
import { CardDaemon } from "../plan/cardOnScreen";
import {
  Layout,
  offScreen,
  onScreen,
  paneIsRead,
  RUN_ADDRESS,
  renderRunApp,
  settle,
} from "../runWindowApp";

/** Opens a step of the card called `name`, with `notes` kept for its decision. */
async function open(name: string, step: string, notes: readonly Partial<NoteView>[] = []) {
  onScreen();
  new Layout();
  const daemon = new CardDaemon(name);
  for (const decision of daemon.at.decisions) {
    decision.notes = notes.map((note, index) => ({ ...NOTE, index, ...note }));
  }
  renderRunApp(daemon, `${RUN_ADDRESS}?place=step:${step}`);
  await settle();
  daemon.chatIsRead();
  await settle();
  await paneIsRead();
  const user = userEvent.setup({ delay: null });
  const press = async (name: string, where: HTMLElement) => {
    await user.click(within(where).getByRole("button", { name }));
    await settle();
  };
  return { daemon, press };
}

const NOTE: NoteView = {
  index: 0,
  author: "leo",
  part: { kind: "plan" },
  state: "pending",
  text: "",
};

/** The part of the pane under `heading`. */
function section(heading: string): HTMLElement {
  return screen.getByRole("heading", { name: heading }).closest("section") as HTMLElement;
}
const changes = () => section("What it changes");
const numbers = (path: string) =>
  within(changes())
    .getAllByRole("region", { name: path })
    .map((code) => [...code.querySelectorAll(".code-number")].map((line) => line.textContent));
/** The place the note in the box is about. */
function quoted(): string | undefined {
  const box = screen.getByRole("region", { name: "Write to the run" });
  return box.querySelector(".run-quoted .run-chip")?.textContent ?? undefined;
}

beforeEach(() => vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true));
afterEach(() => {
  cleanup();
  offScreen();
});

it("counts the lines of a file through every change, and points at one of them alone", async () => {
  const { press } = await open("fix/round-2", "cap");
  expect(numbers("tests/retry.rs")).toEqual([
    ["1", "2", "3"],
    ["4", "5", "6"],
  ]);
  const [, second] = within(changes()).getAllByRole("region", { name: "tests/retry.rs" });
  await press("Line 5", second as HTMLElement);
  expect(changes().querySelectorAll("[data-chosen='true']")).toHaveLength(1);
  await press("Quote in note", second as HTMLElement);
  expect(quoted()).toBe("tests/retry.rs:5");
});

it("shows once a note on all a step does to a file with several changes", async () => {
  const part = { kind: "change", step: "cap", path: "tests/retry.rs" } as const;
  await open("fix/round-2", "cap", [{ part, text: "Name both after what they prove." }]);
  expect(changes().textContent?.split("Name both after what they prove.")).toHaveLength(2);
});

it("takes the words of a change with no code to the note, and shows a note on them", async () => {
  const says = "Frees 433 GB of the main database.";
  const part = {
    kind: "change",
    step: "delete-old",
    path: "migrations/0084_drop_invoices.sql",
  } as const;
  const passage = { start: 1, end: 1 };
  const { press } = await open("move/proposed", "delete-old", [
    { part, passage, text: "Is the copy still there?" },
  ]);
  expect(changes().querySelector(".code-block")).toBeNull();
  expect(changes().textContent).toContain("Is the copy still there?");
  const told = () => within(changes()).getByRole("button", { name: says });
  expect(told().getAttribute("aria-pressed")).toBe("false");
  await press(says, changes());
  expect(told().getAttribute("aria-pressed")).toBe("true");
  await press("Quote in note", changes());
  expect(quoted()).toBe("migrations/0084_drop_invoices.sql:1");
});

it("opens how a step is checked where somebody left a note in it", async () => {
  await open("fix/round-2", "cap", [
    {
      part: { kind: "proof", step: "cap" },
      passage: { start: 2, end: 2 },
      text: "Count them from the first try.",
    },
  ]);
  const proof = document.querySelector(".run-side details") as HTMLDetailsElement;
  expect(proof.open).toBe(true);
  const [, second] = within(proof).getAllByRole("listitem");
  expect(second?.textContent).toContain("A silent address gets 549 tries in three days");
  expect(second?.textContent).toContain("Count them from the first try.");
});

it("leaves how a step is checked closed until somebody asks for it", async () => {
  await open("fix/round-2", "cap");
  const proof = document.querySelector(".run-side details") as HTMLDetailsElement;
  expect(proof.open).toBe(false);
});
