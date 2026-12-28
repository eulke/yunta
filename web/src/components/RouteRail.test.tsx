// @vitest-environment jsdom
import { cleanup, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, expect, it, vi } from "vitest";
import type { RouteStop, RunView, StepStanding, VisitsSign } from "../protocol/generated";
import { RouteRail } from "./RouteRail";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

// The keys scroll nothing they cannot reach.
it.each([
  [400, 0],
  [200, -1],
])("is within reach of the keys when its stops take %i of 200 pixels", (width, tabIndex) => {
  vi.spyOn(Element.prototype, "scrollWidth", "get").mockReturnValue(width);
  vi.spyOn(Element.prototype, "clientWidth", "get").mockReturnValue(200);
  render(<RouteRail stops={[{ kind: "agent", label: "sort", standing: { kind: "ahead" } }]} />);
  expect(screen.getByRole("list", { name: "Steps" }).tabIndex).toBe(tabIndex);
});

/** The stops in their order, each as a screen reader is told it. */
function read(): string[] {
  const rail = screen.getByRole("list", { name: "Steps" });
  return within(rail)
    .getAllByRole("listitem")
    .map((stop) => stop.textContent ?? "");
}

const here = () => document.querySelector("[aria-current=step]")?.textContent;

const STOPS: readonly RouteStop[] = [
  { kind: "agent", label: "sort", standing: { kind: "done" } },
  { kind: "gate", label: "depth", standing: { kind: "answered" } },
  { kind: "agent", label: "fix", standing: { kind: "running" } },
  { kind: "command", label: "tests", standing: { kind: "failed" } },
  { kind: "undecided", label: "steps depend on depth", standing: { kind: "ahead" } },
  { kind: "gate", label: "ship", standing: { kind: "asks" } },
  { kind: "pull_request", label: "pr", standing: { kind: "left_out" } },
];

it("tells where the run is and how each stop stands, with no color needed", () => {
  render(<RouteRail stops={STOPS} />);
  expect(read()).toEqual([
    "sort, done",
    "depth, done",
    "fix, running",
    "tests, failed",
    "steps depend on depth",
    "ship, asks you",
    "pr",
  ]);
  expect(here()).toBe("fix, running");
});

const waits = { kind: "waiting", on: "gate" } as const;

it.each<[string, StepStanding[], string | undefined]>([
  ["what waits for a person", [waits, { kind: "running" }, { kind: "failed" }], "a, needs you"],
  ["what is at work", [{ kind: "running" }, { kind: "failed" }, { kind: "ahead" }], "a, running"],
  ["what failed", [{ kind: "done" }, { kind: "failed" }, { kind: "ahead" }], "b, failed"],
  ["where it stopped", [{ kind: "done" }, { kind: "stopped" }, { kind: "ahead" }], "b, stopped"],
  ["nothing once it ended", [{ kind: "done" }, { kind: "done" }, { kind: "done" }], undefined],
])("marks as the stop the run is at %s", (_, standings, at) => {
  const stops = standings.map(
    (standing, place) => ({ kind: "command", label: "abc"[place] ?? "", standing }) as const,
  );
  render(<RouteRail stops={stops} />);
  expect(here()).toBe(at);
});

it("paints nothing for a run whose route says no stops", () => {
  const { container } = render(<RouteRail stops={[]} />);
  expect(container.childElementCount).toBe(0);
});

const CAME_BACK: VisitsSign = {
  total: 4,
  title: "Visited 4 times",
  parts: [
    { mark: "failed", count: 3, said: "failed 3 times" },
    { mark: "done", count: 1, said: "then done" },
  ],
};

/** The rail of a run on its way, which leads to what each step did. */
function railOf(stops: readonly RouteStop[], decisions: Partial<RunView["decisions"][number]>[]) {
  const goTo = vi.fn();
  const run = { decisions } as RunView;
  render(<RouteRail stops={stops} way={{ run, entryOf: (step) => `step:${step}`, goTo }} />);
  return goTo;
}

it("says in the name of a stop how many times the run came to it, and shows the card", async () => {
  const user = userEvent.setup();
  const goTo = railOf(
    [
      {
        kind: "command",
        label: "check",
        node: "check",
        standing: { kind: "done" },
        sign: CAME_BACK,
      },
    ],
    [],
  );
  const says = { name: "check, done. Visited 4 times: failed 3 times, then done", description: "" };
  await user.tab();
  expect(document.querySelector(".count-card")?.textContent).toContain("then done");
  const stop = screen.getByRole("button", says);
  await user.keyboard("{Escape}");
  expect(document.querySelector(".count-card")).toBeNull();
  await user.click(stop);
  expect(goTo).toHaveBeenCalledWith("step:check");
});

it("says who must answer the stop that waits", () => {
  const held = { node: "ship", open: true, kind: "gate" } as const;
  const stops: RouteStop[] = [{ kind: "gate", label: "ship", node: "ship", standing: waits }];
  railOf(stops, [{ ...held, can_resolve: false }]);
  expect(read()).toEqual(["ship, waiting for an approver"]);
});

it("tells a gate that a run on its way has yet to reach like any other stop ahead", () => {
  railOf(STOPS, []);
  expect(read()[1]).toBe("depth");
  expect(read()[5]).toBe("ship");
});
