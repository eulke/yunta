// @vitest-environment jsdom
// What the steps of a run say in its record: the order of the rail, and the model each one ran on
// or starts with.
//
// Reached by: `web/src/features/runs/runView.ts`, `web/src/features/models/ModelInUse.tsx`,
// `crates/protocol/src/views.rs`.

import { cleanup, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { NodeRouteView, RouteStop, SessionView } from "../../../protocol/generated";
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

const step = (path: string, more: Partial<NodeRouteView> = {}): NodeRouteView => ({
  path,
  kind: "agent",
  in_walk: true,
  status: "pending",
  visits: 0,
  ...more,
});
const stop = (node: string) => ({ kind: "agent", label: node, mark: "ahead", node }) as RouteStop;
const seat = { runner: "builder", picked: false };

/** What the record says of each step, one text for each. */
async function steps(
  nodes: NodeRouteView[],
  stops: string[],
  sessions: Partial<SessionView>[] = [],
): Promise<string[]> {
  onScreen();
  new Layout();
  const daemon = new RunDaemon("building");
  Object.assign(daemon.at.run, { route: { nodes, stops: stops.map(stop) }, sessions });
  daemon.answers["workflow.graph"] = () => ({ nodes: [], edges: [] });
  renderRunApp(daemon, `${RUN_ADDRESS}?record=steps`);
  await settle();
  const list = document.querySelector<HTMLElement>(".run-steps");
  if (!list) throw new Error("the record shows no steps");
  return within(list)
    .getAllByRole("listitem")
    .map(({ textContent }) => (textContent ?? "").replace(/\s+/g, " "));
}

it("stand in the order of the rail, and the ones it leaves out come after", async () => {
  const nodes = ["optional", "review", "plan", "build"].map((path) => step(path));
  const said = await steps(nodes, ["plan", "build", "review"]);
  expect(said.map((words) => words.match(/^[a-z]+(?=Optional|pending)/)?.[0])).toEqual([
    "plan",
    "build",
    "review",
    "optional",
  ]);
});

it("say the model they start with, whose it is among several, and then the one of the session", async () => {
  const [draft, review, ship] = await steps(
    [
      step("draft", {
        status: "running",
        visits: 1,
        seats: [{ ...seat, role: "builder", cli: "claude", model: "Haiku 5.5 · Medium" }],
      }),
      step("review", {
        seats: [
          { ...seat, role: "reviewer", cli: "claude", model: "Opus 5.6 · High" },
          { ...seat, role: "reviewer-2", cli: null, model: "Antigravity default" },
        ],
      }),
      step("ship", { kind: "gate" }),
    ],
    ["draft", "review", "ship"],
    [
      {
        id: "01J0000000000000000DRAFT01",
        node: "draft",
        visit: 1,
        runner: "builder",
        cli: "codex",
        model: "gpt-6.2-sol",
        model_name: "GPT 6.2 Sol",
        effort: "medium",
        took_over: { from: "Haiku 5.5", because: "ran out of quota" },
      },
    ],
  );
  expect(draft).toContain("GPT 6.2 Sol · Medium, because Haiku 5.5 ran out of quota");
  expect(draft).not.toContain("builder");
  expect(review).toContain("reviewer Opus 5.6 · High");
  expect(review).toContain("reviewer-2 Antigravity default");
  expect(ship).toBe("shippending");
});
