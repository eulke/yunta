// @vitest-environment jsdom
import { cleanup, render, screen, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import type { RouteStop } from "../protocol/generated";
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
  render(<RouteRail stops={[{ kind: "agent", label: "sort", mark: "ahead" }]} />);
  expect(screen.getByRole("list", { name: "Steps" }).tabIndex).toBe(tabIndex);
});

/** The stops in their order, each as a screen reader is told it. */
function read(): string[] {
  const rail = screen.getByRole("list", { name: "Steps" });
  return within(rail)
    .getAllByRole("listitem")
    .map((stop) => stop.textContent ?? "");
}

it("tells where the run is and what became of each stop, with no color needed", () => {
  const stops: RouteStop[] = [
    { kind: "agent", label: "sort", mark: "done" },
    { kind: "gate", label: "depth", mark: "answered" },
    { kind: "agent", label: "fix", mark: "running" },
    { kind: "command", label: "tests", mark: "failed" },
    { kind: "undecided", label: "steps depend on depth", mark: "ahead" },
    { kind: "gate", label: "ship", mark: "asks" },
    { kind: "pull_request", label: "pr", mark: "ahead" },
  ];
  render(<RouteRail stops={stops} />);
  expect(read()).toEqual([
    "sort, done",
    "depth, decided",
    "fix, running",
    "tests, failed",
    "steps depend on depth",
    "ship, asks you",
    "pr",
  ]);
  expect(document.querySelector("[aria-current=step]")?.textContent).toBe("fix, running");
});

it.each([
  ["what waits for a person", ["waiting", "running", "failed"], "a, waits for an answer"],
  ["what is at work", ["running", "failed", "ahead"], "a, running"],
  ["what failed", ["done", "failed", "ahead"], "b, failed"],
  ["where it stopped", ["done", "stopped", "ahead"], "b, stopped"],
  ["nothing once it ended", ["done", "done", "done"], undefined],
] as const)("marks as the stop the run is at %s", (_, marks, here) => {
  const stops = marks.map(
    (mark, at) => ({ kind: "command", label: "abc"[at] ?? "", mark }) as const,
  );
  render(<RouteRail stops={stops} />);
  expect(document.querySelector("[aria-current=step]")?.textContent).toBe(here);
});

it("paints nothing for a run whose route says no stops", () => {
  const { container } = render(<RouteRail stops={[]} />);
  expect(container.childElementCount).toBe(0);
});
