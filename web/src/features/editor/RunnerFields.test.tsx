// @vitest-environment jsdom
// The runner and the model the workflow inspector shows come from the selected project.
// Reached by: `web/src/features/models/projectRunners.ts`, `web/src/features/editor/NodeInspector.tsx`.

import {
  createMemoryHistory,
  createRootRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { cleanup, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { WasmGraphNode, WorkflowEditOp } from "../../lib/domainWasm";
import { yuntaClient } from "../../protocol/client";
import type { Config } from "../../protocol/generated";
import { PICKER_SCRIPT } from "../models/pickerScript";
import { NodeInspector } from "./NodeInspector";
import { useProjectRunners } from "./RunnerFields";

const PROJECT: Config = {
  version: 1,
  runners: {
    builder: { provider: "claude", model: "opus", effort: "high", icon: "fox" },
    fixer: { provider: "claude", model: "claude-opus-5-5", effort: "medium" },
    reviewer: { provider: "codex", effort: "medium", icon: "owl" },
  },
} as unknown as Config;

function step(kind: string, properties: [string, string | null][]): WasmGraphNode {
  return {
    id: "implement",
    kind,
    standby: false,
    invariant: false,
    start_line: 3,
    end_line: 8,
    after: [],
    reads: [],
    writes: [],
    options: [],
    on_failure: [],
    properties,
  };
}

/** The inspector of `node`, or of the workflow, in `payments-api`. Gives the edits it applied. */
async function inspect(
  node: WasmGraphNode | null,
  {
    root = [["defaults", null]] as [string, string | null][],
    readOnly = false,
    config = PROJECT as Config | null,
  } = {},
) {
  vi.spyOn(yuntaClient, "call").mockImplementation((async (method: string) =>
    method === "provider.models" ? PICKER_SCRIPT.lists : {}) as typeof yuntaClient.call);
  const edits: WorkflowEditOp[] = [];
  const route = createRootRoute({
    component: function Inspector() {
      const runners = useProjectRunners("payments-api", config);
      return (
        <NodeInspector
          node={node}
          allNodeIds={["implement"]}
          edges={[]}
          rootProperties={root}
          runners={runners}
          ways={null}
          past={null}
          faults={[]}
          readOnly={readOnly}
          draft={{ rename: null, edit: null }}
          onDraft={() => {}}
          onApplyEdit={(...applied) => {
            edits.push(...applied.filter((edit) => edit !== undefined));
            return true;
          }}
          onSelect={() => {}}
          onBlocked={() => {}}
        />
      );
    },
  });
  const router = createRouter({ routeTree: route, history: createMemoryHistory() });
  render(<RouterProvider router={router} />);
  await screen.findByRole("heading", { name: /runner$|^Reviewers$/i });
  return { edits, user: userEvent.setup({ delay: null }) };
}

const control = (name: RegExp | string) => screen.findByRole("button", { name });

/** Each row of the open picker: the runner, what it follows, and whether it is the one in use. */
function rows() {
  return screen
    .getAllByRole("radio")
    .map((row) =>
      [row.textContent?.replace(/\s+/g, " ").trim(), row.getAttribute("aria-checked")].join(" / "),
    );
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("the runner of a step in Studio", () => {
  it("says what it runs today in this project, and is chosen among its runners", async () => {
    const { edits, user } = await inspect(step("agent", [["runner", "builder"]]));
    const runner = await control("Runner: builder, Opus 5.6 · High, Claude Code");
    expect(runner.querySelector('[data-face="fox"]')).toBeTruthy();
    expect(
      screen.getByText(
        "In payments-api it runs Opus 5.6. Another project can use other models without touching this workflow.",
      ),
    ).toBeTruthy();
    await user.click(runner);
    expect(rows()).toEqual([
      "builder Latest Opus · High / true",
      "fixer Opus 5.5 · Medium / false",
      "reviewer Codex default · Medium / false",
    ]);
    const picker = within(screen.getByRole("dialog", { name: "Runner" }));
    const reviewer = picker.getByRole("radio", { name: /^reviewer/ });
    expect(reviewer.querySelector('[data-face="owl"]')).toBeTruthy();
    expect(picker.getByRole("radio", { name: /^fixer/ }).querySelector("[data-face]")).toBeNull();
    expect(picker.getByText("Each project sets its models.")).toBeTruthy();
    const settings = picker.getByRole("link", { name: "Open Settings" });
    expect(settings.getAttribute("href")).toBe("/settings/project#runners");
    await user.click(screen.getByRole("radio", { name: /^fixer/ }));
    expect(edits).toEqual([{ op: "set_key", node: "implement", key: "runner", value: "fixer" }]);
    expect(screen.queryByRole("dialog"), "a pick closes it").toBeNull();
    expect(document.activeElement).toBe(runner);
  });

  it("keeps a name the project does not have, and marks it", async () => {
    const { edits, user } = await inspect(step("tasks", [["runner", "docs"]]));
    const runner = await control("Runner: docs, not in payments-api");
    expect(screen.queryByText(/Another project can use/)).toBeNull();
    await user.click(runner);
    expect(rows()[0]).toBe("docs not in payments-api / true");
    await user.click(screen.getByRole("radio", { name: /^docs/ }));
    expect(edits, "the one in use changes nothing").toEqual([]);
  });

  it("is the one of the workflow when the step names none", async () => {
    const root: [string, string | null][] = [["defaults", '{"runner": "fixer", "loads": "run"}']];
    const { edits, user } = await inspect(step("agent", [["runner", null]]), { root });
    await user.click(
      await control("Runner: fixer, the workflow's default, Opus 5.5 · Medium, Claude Code"),
    );
    expect(rows()).toHaveLength(3);
    await user.click(screen.getByRole("radio", { name: /^reviewer/ }));
    expect(edits).toEqual([{ op: "set_key", node: "implement", key: "runner", value: "reviewer" }]);
  });

  it("goes back to the one of the workflow", async () => {
    const root: [string, string | null][] = [["defaults", '{"runner": "fixer"}']];
    const { edits, user } = await inspect(step("agent", [["runner", "builder"]]), { root });
    await user.click(await control(/^Runner: builder/));
    expect(rows()[0]).toBe("Workflow default fixer / false");
    await user.click(screen.getByRole("radio", { name: /^Workflow default/ }));
    expect(edits).toEqual([{ op: "remove_key", node: "implement", key: "runner" }]);
  });

  it("asks for one when neither the step nor the workflow names it", async () => {
    await inspect(step("agent", [["runner", null]]));
    expect(await control("Runner: Choose a runner")).toBeTruthy();
  });

  it("says the name alone while the settings of the project are on their way", async () => {
    await inspect(step("agent", [["runner", "builder"]]), { config: null });
    expect((await control("Runner: builder")).querySelector("[data-face]")).toBeNull();
    expect(screen.queryByText(/not in payments-api/)).toBeNull();
  });

  it("cannot change in a workflow a person can only read", async () => {
    await inspect(step("agent", [["runner", "builder"]]), { readOnly: true });
    expect(((await control(/^Runner: builder/)) as HTMLButtonElement).disabled).toBe(true);
  });
});

describe("the reviewers of a step in Studio", () => {
  const REVIEW: [string, string | null][] = [
    ["runner", null],
    ["runners", '["builder", "reviewer"]'],
  ];

  it("are chosen one by one", async () => {
    const { edits, user } = await inspect(step("agent", REVIEW));
    await control("Reviewer 1: builder, Opus 5.6 · High, Claude Code");
    expect(screen.getByText(/^In payments-api they run Opus 5.6 and GPT 6.3 Astra\./)).toBeTruthy();
    expect(screen.queryByRole("button", { name: /^Runner:/ })).toBeNull();
    await user.click(await control(/^Reviewer 2: reviewer/));
    await user.click(screen.getByRole("radio", { name: /^fixer/ }));
    await user.click(await control("Remove reviewer builder"));
    await user.click(await control("Add reviewer"));
    await user.click(screen.getByRole("radio", { name: /^fixer/ }));
    const set = (value: string) => ({ op: "set_key", node: "implement", key: "runners", value });
    expect(edits).toEqual([
      set("[builder, fixer]"),
      set("[reviewer]"),
      set("[builder, reviewer, fixer]"),
    ]);
  });

  it("go with the last one, and the step has a runner again", async () => {
    const only: [string, string | null][] = [
      ["runner", null],
      ["runners", '["builder"]'],
    ];
    const { edits, user } = await inspect(step("agent", only));
    await user.click(await control("Remove reviewer builder"));
    expect(edits).toEqual([{ op: "remove_key", node: "implement", key: "runners" }]);
  });

  it.each([
    ["the one it names", "builder"],
    ["the workflow's default", null],
  ])("start from the runner the step had, %s", async (_, runner) => {
    const one: [string, string | null][] = [
      ["runner", runner],
      ["runners", null],
    ];
    const root: [string, string | null][] = [["defaults", '{"runner": "builder"}']];
    const { edits, user } = await inspect(step("agent", one), { root });
    await user.click(await control("Add reviewer"));
    await user.click(screen.getByRole("radio", { name: /^reviewer/ }));
    expect(edits).toEqual([
      { op: "set_key", node: "implement", key: "runners", value: "[builder, reviewer]" },
      ...(runner === null ? [] : [{ op: "remove_key", node: "implement", key: "runner" }]),
    ]);
  });
});

describe("the default runner of a workflow in Studio", () => {
  it("is chosen, and taken out, without the rest of its defaults", async () => {
    const root: [string, string | null][] = [["defaults", '{"runner": "builder", "loads": "run"}']];
    const { edits, user } = await inspect(null, { root });
    await user.click(await control("Default runner: builder, Opus 5.6 · High, Claude Code"));
    await user.click(screen.getByRole("radio", { name: /^fixer/ }));
    await user.click(await control(/^Default runner: builder/));
    await user.click(screen.getByRole("radio", { name: /^None/ }));
    expect(edits).toEqual([
      { op: "set_default_runner", runner: "fixer" },
      { op: "set_default_runner", runner: null },
    ]);
  });

  it("is nobody until a person chooses", async () => {
    const { edits, user } = await inspect(null);
    await user.click(await control("Default runner: None"));
    await user.click(screen.getByRole("radio", { name: /^builder/ }));
    expect(edits).toEqual([{ op: "set_default_runner", runner: "builder" }]);
  });
});
