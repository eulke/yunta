// @vitest-environment jsdom
import {
  createMemoryHistory,
  createRootRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { cleanup, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { WasmGraphNode, WorkflowEditOp } from "../../lib/domainWasm";
import { yuntaClient } from "../../protocol/client";
import type { LeewaySetting } from "../../protocol/generated";
import { layerSaying } from "../outside-plan/layerScript";
import { type InspectorDraft, NodeInspector, pendingName } from "./NodeInspector";
import { useRoleChoices } from "./RoleFields";

const LIMIT: [string, string | null][] = [
  ["max_cost", "$0.50"],
  ["max_tokens", null],
];

/** The inspector of a step that says `said`. */
async function inspect(
  said: string | null,
  {
    kind = "tasks",
    ways = layerSaying() as LeewaySetting | null,
    before = LIMIT,
    readOnly = false,
  } = {},
) {
  vi.spyOn(yuntaClient, "call").mockImplementation((async () => []) as typeof yuntaClient.call);
  const node: WasmGraphNode = {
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
    properties: [...before, ["expects", "a tree"], ["outside_plan", said]],
  };
  const edits: WorkflowEditOp[] = [];
  let pending: string | null = null;
  const route = createRootRoute({
    component: function Inspector() {
      const roleChoices = useRoleChoices("payments-api", null);
      const [draft, setDraft] = useState<InspectorDraft>({ rename: null, edit: null });
      pending = pendingName(draft);
      return (
        <NodeInspector
          node={node}
          allNodeIds={["implement"]}
          edges={[]}
          rootProperties={[]}
          past={null}
          roleChoices={roleChoices}
          ways={ways}
          faults={[]}
          readOnly={readOnly}
          draft={draft}
          onDraft={setDraft}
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
  await screen.findByText("Outside the plan", {}, { timeout: 10_000 });
  return { edits, user: userEvent.setup({ delay: null }), pending: () => pending };
}

const picker = () => screen.getByRole<HTMLSelectElement>("combobox", { name: "Outside the plan" });
const place = (at: number) =>
  screen.getByRole<HTMLInputElement>("textbox", { name: `In these places ${at}` });
const files = () =>
  screen.getByRole<HTMLInputElement>("textbox", { name: "Or past files in one step" });
const apply = () => screen.getByRole<HTMLButtonElement>("button", { name: "Apply" });
const sets = (value: string) => ({
  op: "set_key",
  node: "implement",
  key: "outside_plan",
  value,
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("how far a step goes by itself, in Studio", () => {
  it("is as in Settings until the step says it, right after what the step may spend", async () => {
    const { edits, user } = await inspect(null);
    expect([...picker().options].map(({ text }) => text)).toEqual([
      "As in Settings",
      "Go on and say so",
      "Ask first in some cases",
      "Always ask first",
      "Stay inside the plan",
    ]);
    expect(picker().selectedOptions[0]?.text).toBe("As in Settings");
    const forms = [...document.querySelectorAll("form")];
    const cost = screen.getByLabelText("implement: Cost limit");
    const limit = forms.findIndex((form) => form.contains(cost));
    expect(forms[limit + 1]?.contains(picker())).toBe(true);
    expect(forms[limit + 2]?.contains(screen.getByLabelText("Expects"))).toBe(true);
    await user.selectOptions(picker(), "Stay inside the plan");
    expect(edits).toEqual([sets("never")]);
  });

  it("goes back to what Settings say", async () => {
    const { edits, user } = await inspect("ask");
    expect(picker().selectedOptions[0]?.text).toBe("Always ask first");
    await user.selectOptions(picker(), "As in Settings");
    expect(edits).toEqual([{ op: "remove_key", node: "implement", key: "outside_plan" }]);
  });

  it("holds the places back until they are applied, and says what it lacks", async () => {
    const { edits, user, pending } = await inspect(null);
    await user.selectOptions(picker(), "Ask first in some cases");
    expect(pending()).toBe("Outside the plan");
    expect(screen.getByText("Name a place or a number of files.")).toBeTruthy();
    expect(apply().disabled).toBe(true);
    await user.type(place(1), "migrations/**");
    expect(edits).toEqual([]);
    await user.keyboard("{Enter}");
    expect(edits).toEqual([sets("{ ask_in: [migrations/**] }")]);
    expect(pending()).toBeNull();
  });

  it("lets a person leave the places as they were", async () => {
    const { edits, user, pending } = await inspect('{"ask_in":["migrations/**"]}');
    await user.type(place(1), "x");
    await user.keyboard("{Escape}");
    expect([place(1).value, pending(), edits]).toEqual(["migrations/**", null, []]);
  });

  it("shows every case the file has, and keeps the ones nobody touched", async () => {
    const { edits, user } = await inspect('{"ask_in":["migrations/**"],"ask_after_files":4}');
    expect([place(1).value, files().value]).toEqual(["migrations/**", "4"]);
    await user.click(screen.getByRole("button", { name: "Add a place" }));
    await user.type(place(2), "src/a b, c");
    await user.click(apply());
    expect(edits).toEqual([sets('{ ask_in: [migrations/**, "src/a b, c"], ask_after_files: 4 }')]);
  });

  it("stays a field of text while the ways are not read, or for one they do not have", async () => {
    await inspect("ask", { ways: null });
    expect(screen.queryByRole("combobox", { name: "Outside the plan" })).toBeNull();
    expect(screen.getByRole<HTMLInputElement>("textbox", { name: "Outside the plan" }).value).toBe(
      "ask",
    );
    cleanup();
    await inspect("sometimes");
    expect(screen.queryByRole("combobox", { name: "Outside the plan" })).toBeNull();
  });

  it("cannot be changed by who only reads", async () => {
    await inspect('{"go_on_in":["docs/**"]}', { readOnly: true });
    expect(picker().disabled).toBe(true);
    const except = screen.getByRole<HTMLInputElement>("textbox", {
      name: "Except in these places 1",
    });
    expect([except.value, except.disabled]).toEqual(["docs/**", true]);
    expect(screen.queryByRole("button", { name: /place|Remove docs/ })).toBeNull();
  });
});
