// @vitest-environment jsdom
// What a run used, in its record: the figures of its bars, and how a person reaches each one with a
// pointer, with the keyboard, and in rows. What the figures say is proven in `usageWords.test.tsx`
// and `runWords.test.ts`.
//
// Reached by: `crates/protocol/src/views.rs`, `crates/testkit/data/run_window_script.json`.

import { act, cleanup, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { SessionView } from "../../../protocol/generated";
import { SENTENCES } from "../recordWords";
import {
  Layout,
  offScreen,
  onScreen,
  RUN_ADDRESS,
  RunDaemon,
  renderRunApp,
  settle,
} from "../runWindowApp";

beforeEach(() => vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true));
afterEach(() => {
  cleanup();
  offScreen();
});

async function opensUsage(moment: string, change: (daemon: RunDaemon) => void = () => {}) {
  onScreen();
  new Layout();
  const daemon = new RunDaemon(moment);
  change(daemon);
  renderRunApp(daemon, `${RUN_ADDRESS}?record=usage`);
  await settle();
  return userEvent.setup({ delay: null });
}

function said(element: Element | null | undefined): string {
  return (element?.textContent ?? "").replace(/\s+/g, " ").trim();
}

function overABar(): string | null {
  const words = document.querySelector(".part-says");
  return words && said(words);
}

function bar(starts: string): HTMLElement {
  return screen.getByRole("group", { name: new RegExp(`^${starts.replaceAll("$", "\\$")}`) });
}

it("tells each part of a bar to who points at it", async () => {
  const user = await opensUsage("spending");
  const parts = within(bar("Cost: $16.75")).getAllByRole("img");
  expect(parts.map((part) => part.getAttribute("aria-label"))).toEqual([
    "Cache read $1.58",
    "New input <$0.01",
    "Cache write $10.34",
    "Output $4.83",
  ]);
  expect(overABar()).toBeNull();
  await user.hover(parts[2] as HTMLElement);
  expect(overABar()).toBe("Cache write $10.34");
  await user.unhover(parts[2] as HTMLElement);
  expect(overABar()).toBeNull();
});

it("comes to a bar once with Tab, and walks its parts with the arrows", async () => {
  const user = await opensUsage("spending");
  const parts = within(bar("Tokens: 8.68M")).getAllByRole("img");
  const tokens = within(bar("Tokens: 8.19M"));
  act(() => parts[0]?.focus());
  expect(overABar()).toBe("Cache read 7,912,807");
  await user.keyboard("{ArrowRight}{ArrowRight}");
  expect(overABar()).toBe("Cache write 646,025");
  await user.keyboard("{End}{ArrowRight}");
  expect(overABar()).toBe("Output 120,782");
  await user.tab();
  await user.tab();
  expect(document.activeElement).toBe(tokens.getAllByRole("img")[0]);
  await user.tab({ shift: true });
  await user.tab({ shift: true });
  expect(document.activeElement, "it comes back to the part it left").toBe(parts[3]);
});

it("takes the words of a part away with Escape before it closes the record", async () => {
  const user = await opensUsage("spending");
  act(() => within(bar("Cost: $16.75")).getAllByRole("img")[0]?.focus());
  await user.keyboard("{Escape}");
  expect(overABar()).toBeNull();
  expect(screen.getByRole("heading", { name: "By provider" })).toBeTruthy();
  await user.keyboard("{Escape}");
  await settle();
  expect(screen.queryByRole("heading", { name: "By provider" })).toBeNull();
});

it("has every figure of the bars in rows", async () => {
  const user = await opensUsage("spending");
  await user.click(screen.getByText("See the figures as tables"));
  const [providers, steps] = screen.getAllByRole("table");
  const rows = (table: HTMLElement | undefined) =>
    [...(table?.querySelectorAll("tbody > tr") ?? [])].map((row) => [...row.children].map(said));
  expect(rows(providers).slice(0, 5)).toEqual([
    ["Claude Code Fable 5.2, 15 sessions", "8,679,906", "$16.75"],
    ["Cache read", "7,912,807", "$1.58"],
    ["New input", "292", "<$0.01"],
    ["Cache write", "646,025", "$10.34"],
    ["Output", "120,782", "$4.83"],
  ]);
  expect(rows(providers)[8], "a price nobody parts by kind").toEqual([
    "Cache write",
    "0",
    "Not known",
  ]);
  expect(rows(steps)).toContainEqual(["plan", "$3.85"]);
});

it("says nothing was used, with no meter, before anything is", async () => {
  await opensUsage("capping_on_sol");
  expect(screen.getByText(SENTENCES.nothing_used)).toBeTruthy();
  expect(screen.queryByRole("heading", { name: "By provider" })).toBeNull();
});

function sessionOf(session: SessionView | undefined, at: number, cost: string): SessionView {
  if (!session) throw new Error("the moment has no session");
  const nothing = { cost: "0", tokens: 0 };
  const accounting = {
    task: `task-${at}`,
    tokens: { uncached_input: 10, output: 5, cache_read: 0, cache_write: 0 },
    turns: 1,
    repair_turns: 0,
    tool_calls: 0,
    tool_errors: 0,
    prompt_bytes: 9,
    meter: {
      spent: { cost, tokens: 15 },
      in_progress: nothing,
      reserved: nothing,
      limit: {},
      measure: "cost",
      level: "clear",
      amount: `$${cost}`,
      reader: `$${cost}`,
    },
  } as const;
  return { ...session, id: `${session.id}${at}`, accounting };
}

function sessions(): string[] {
  const list = screen.getByRole("region", { name: "By session" });
  return [...list.querySelectorAll("summary")].map(said);
}

it("starts with the sessions that cost most, and goes on at the first of the rest", async () => {
  const user = await opensUsage("spending", ({ at: { run } }) => {
    const [first] = run.sessions;
    run.sessions = Array.from({ length: 7 }, (_, at) => sessionOf(first, at, `${at + 1}.00`));
  });
  const names = () => sessions().map((says) => says.slice(0, "task-0".length));
  expect(names()).toEqual(["task-6", "task-5", "task-4", "task-3", "task-2"]);
  await user.click(screen.getByRole("button", { name: "Show all 7" }));
  expect(names()).toHaveLength(7);
  expect(said(document.activeElement)).toBe(sessions()[5]);
  expect(screen.queryByRole("button", { name: /^Show all/ })).toBeNull();
});

it("says of each session the model it ran and the one that answered there, and why in none", async () => {
  await opensUsage("capping_on_sol", ({ at: { run } }) => {
    const stand_in = { model_name: "Opus 4.8", from: "Opus 5.6", because: "flagged" } as const;
    run.sessions = run.sessions.map((session, at) => ({
      ...sessionOf(session, at, `${9 - at}.00`),
      icon: session.agent_profile === "second" ? "owl" : "fox",
      ...(at === 0 ? { stand_in } : {}),
    }));
  });
  expect(sessions()).toEqual([
    "task-0builder Opus 5.6 then Opus 4.8 visit 1$9.00",
    "task-1second GPT 6.2 Sol · Medium visit 1$8.00",
    "task-2builder Opus 5.6 · High visit 1$7.00",
  ]);
  const usage = within(screen.getByRole("region", { name: "By session" }));
  expect(usage.getByText("second").querySelector('[data-face="owl"]')).toBeTruthy();
  expect(screen.getAllByText(SENTENCES.output_counts_reasoning)).toHaveLength(3);
});
