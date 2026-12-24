// @vitest-environment jsdom
import { cleanup, render, screen, within } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";
import type { RouteStop } from "../protocol/generated";
import { RouteRail } from "./RouteRail";

afterEach(cleanup);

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

it("marks the stop that waits for the person as the one the run is at", () => {
  render(
    <RouteRail
      stops={[
        { kind: "agent", label: "sort", mark: "done" },
        { kind: "gate", label: "ship", mark: "waiting" },
      ]}
    />,
  );
  expect(document.querySelector("[aria-current=step]")?.textContent).toBe("ship, waits for you");
});

it("paints nothing for a run whose route says no stops", () => {
  const { container } = render(<RouteRail stops={[]} />);
  expect(container.childElementCount).toBe(0);
});
