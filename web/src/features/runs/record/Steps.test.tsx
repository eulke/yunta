// @vitest-environment jsdom
// What the steps of a run say in its record: the order of the rail, and the model each one ran on
// or starts with.
//
// Reached by: `web/src/features/models/relay.ts`, `web/src/features/models/ModelFigure.tsx`,
// `crates/protocol/src/views.rs`.

import { act, cleanup, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { NodeRouteView, RouteStop, SessionView } from "../../../protocol/generated";
import {
  type Asked,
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
  standing: { kind: "ahead" },
  visits: 0,
  ...more,
});
const stop = (node: string) =>
  ({ kind: "agent", label: node, standing: { kind: "ahead" }, node }) as RouteStop;
const seat = { agent_profile: "builder", picked: false };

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
  expect(said.map((words) => words.match(/^[a-z]+(?=not started)/)?.[0])).toEqual([
    "plan",
    "build",
    "review",
    "optional",
  ]);
});

it("say the model they start with, whose it is among several, and then the ones that ran", async () => {
  const session = {
    visit: 1,
    agent_profile: "builder",
    provider: "claude",
    cli: "claude",
    model: "claude-haiku-5-5",
    model_name: "Haiku 5.5",
    effort: "high",
  } as const;
  const visited = {
    standing: { kind: "running" },
    visits: 1,
    seats: [{ ...seat, role: "builder", cli: "claude", model: "Haiku 5.5 · Medium" }],
  } as const;
  const [draft, docs, review, ship] = await steps(
    [
      step("draft", { ...visited, seats: [...visited.seats] }),
      step("docs", { ...visited, seats: [...visited.seats] }),
      step("review", {
        seats: [
          { ...seat, role: "reviewer", icon: "fox", cli: "claude", model: "Opus 5.6 · High" },
          {
            ...seat,
            agent_profile: "auditor",
            role: "reviewer-2",
            icon: "robot",
            cli: null,
            model: "Antigravity default",
          },
        ],
      }),
      step("ship", { kind: "gate" }),
    ],
    ["draft", "docs", "review", "ship"],
    [
      { ...session, id: "01J0000000000000000DRAFT01", node: "draft" },
      {
        ...session,
        id: "01J0000000000000000DRAFT02",
        node: "draft",
        agent_profile: "backup",
        icon: "owl",
        provider: "codex",
        cli: "codex",
        model: "gpt-6.2-sol",
        model_name: "GPT 6.2 Sol",
        effort: "medium",
        goes_on_from: "01J0000000000000000DRAFT01",
        took_over: { from: "Haiku 5.5", because: "out_of_quota" },
      },
      { ...session, id: "01J00000000000000000DOCS01", node: "docs" },
    ],
  );
  expect(draft).toContain("backup Haiku 5.5 then GPT 6.2 Sol out of quota");
  expect(screen.getByText("backup").querySelector('[data-face="owl"]')).toBeTruthy();
  expect(draft).not.toContain("builder");
  expect(docs).toContain("builder Haiku 5.5 · High");
  expect(review).toContain("reviewer builder Opus 5.6 · High");
  expect(review).toContain("reviewer-2 auditor Antigravity default");
  expect(screen.getByText("auditor").querySelector('[data-face="robot"]')).toBeTruthy();
  expect(ship).toBe("shipnot started");
});

it("keeps the assigned role, source and each reviewer identity beside the effective model", async () => {
  const [review, plan] = await steps(
    [
      step("review", {
        seats: ["review-1", "review-2"].map((role) => ({
          ...seat,
          role,
          agent_profile: "auditor",
          binding: { role: "reviewer", source: "person" },
          icon: "owl",
          model: "Opus 5.6",
        })),
      }),
      step("plan", {
        visits: 1,
        standing: { kind: "running" },
        seats: [
          {
            ...seat,
            role: "planner",
            agent_profile: "planner",
            binding: { role: "planner", source: "workflow" },
            model: "Haiku 5.5",
          },
        ],
      }),
    ],
    ["review", "plan"],
    [
      {
        id: "01J0000000000000000DRAFT01",
        visit: 1,
        node: "plan",
        agent_profile: "planner",
        provider: "claude",
        model: "claude-opus-5-6",
        model_name: "Opus 5.6",
      },
    ],
  );
  expect(review).toMatch(/review-1.*reviewer.*auditor.*personal assignment.*Opus 5.6/);
  expect(review).toMatch(/review-2.*reviewer.*auditor.*personal assignment.*Opus 5.6/);
  expect(plan).toMatch(/planner.*workflow default.*Opus 5.6/);
  expect(plan).not.toContain("Haiku");
});

/** Its thread takes longer than everything else a page reads. */
class SlowThread extends RunDaemon {
  private readonly late: Asked[] = [];

  protected override answerRead(asked: Asked): void {
    if (asked.method === "run.thread") this.late.push(asked);
    else super.answerRead(asked);
  }

  threadArrives(): void {
    for (const asked of this.late.splice(0)) super.answerRead(asked);
  }
}

it("name what was decided, and lead to their place, as soon as the thread is read", async () => {
  onScreen();
  new Layout();
  const daemon = new SlowThread("building");
  const [approved] = daemon.at.thread.entries.flatMap(({ body }) =>
    body.kind === "decision" ? [body] : [],
  );
  if (!approved) throw new Error("the script has no answered decision while it builds");
  const { decision: id, node } = approved;
  Object.assign(daemon.at.run, {
    route: {
      nodes: [step(node, { kind: "gate", standing: { kind: "done" }, visits: 1 })],
      stops: [],
    },
    decisions: [{ id, node, kind: "gate", open: false, note_count: 0 }],
  });
  daemon.answers["workflow.graph"] = () => ({ nodes: [], edges: [] });
  renderRunApp(daemon, `${RUN_ADDRESS}?record=steps`);
  await settle();
  expect(screen.getByRole("link", { name: "Decided" })).toBeTruthy();

  await act(async () => daemon.threadArrives());
  await settle();
  expect(screen.getByRole("link", { name: "Decided: Approve plan" })).toBeTruthy();
  expect(screen.getByRole("button", { name: node })).toBeTruthy();
});
