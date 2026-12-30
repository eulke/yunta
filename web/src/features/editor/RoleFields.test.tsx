// @vitest-environment jsdom
// Studio writes names into steps, even when a project assigns a different profile to a role.
// Reached by: `crates/domain-wasm/src/lib.rs`, `web/src/features/models/projectAgentProfiles.ts`, `web/src/features/editor/NodeInspector.tsx`, `web/src/features/editor/WorkflowRoles.tsx`, `web/src/lib/yamlList.ts`.

import {
  createMemoryHistory,
  createRootRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { cleanup, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { WasmGraphNode, WasmWorkflowGraph, WorkflowEditOp } from "../../lib/domainWasm";
import { yuntaClient } from "../../protocol/client";
import type { Config } from "../../protocol/generated";
import { PICKER_SCRIPT } from "../models/pickerScript";
import { type InspectorDraft, NodeInspector } from "./NodeInspector";
import { useRoleChoices } from "./RoleFields";

const PROJECT: Config = {
  version: 1,
  agent_profiles: {
    builder: { provider: "claude", model: "opus", effort: "high", icon: "fox" },
    fixer: { provider: "claude", model: "claude-opus-5-5", effort: "medium" },
    reviewer: { provider: "codex", effort: "medium", icon: "owl" },
  },
} as unknown as Config;

const ROLES: Pick<WasmWorkflowGraph, "roles" | "role_clis" | "role_bindings"> = {
  role_clis: [
    { cli: "claude", efforts: ["low", "high", "max"] },
    { cli: "codex", efforts: ["low", "high"] },
  ],
  roles: {
    reviewer: { cli: "codex", model: "gpt-5.3-codex", effort: "high" },
    builder: { cli: "codex", model: "gpt-5.3-codex" },
  },
  role_bindings: [
    { role: "builder", source: "project", agent_profile: "fixer" },
    { role: "reviewer", source: "workflow", agent_profile: "reviewer" },
    { role: "planner", source: "person", agent_profile: "builder" },
    {
      role: "auditor",
      source: "project",
      agent_profile: "gone",
      problem: "Profile gone is missing.",
    },
    { role: "fixer", source: "agent_profile", agent_profile: "fixer" },
  ],
};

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
    roles = {} as typeof ROLES,
    acceptsEdit = true,
  } = {},
) {
  vi.spyOn(yuntaClient, "call").mockImplementation((async (method: string) =>
    method === "provider.models" ? PICKER_SCRIPT.lists : {}) as typeof yuntaClient.call);
  const edits: WorkflowEditOp[] = [];
  const route = createRootRoute({
    component: function Inspector() {
      const [draft, onDraft] = useState<InspectorDraft>({ rename: null, edit: null });
      const roleChoices = useRoleChoices("payments-api", config, roles);
      return (
        <NodeInspector
          node={node}
          allNodeIds={["implement"]}
          edges={[]}
          rootProperties={root}
          roleChoices={roleChoices}
          ways={null}
          past={null}
          faults={[]}
          readOnly={readOnly}
          draft={draft}
          onDraft={onDraft}
          onApplyEdit={(...applied) => {
            edits.push(...applied.filter((edit) => edit !== undefined));
            return acceptsEdit;
          }}
          onSelect={() => {}}
          onBlocked={() => {}}
        />
      );
    },
  });
  const router = createRouter({ routeTree: route, history: createMemoryHistory() });
  render(<RouterProvider router={router} />);
  await screen.findByRole("heading", { name: /role$|^Reviewers$/i });
  return { edits, user: userEvent.setup({ delay: null }) };
}

const control = (name: RegExp | string) => screen.findByRole("button", { name });

/** Each row of the open picker: the profile, what it follows, and whether it is the one in use. */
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

describe("the role of a step in Studio", () => {
  it("says what it runs today in this project, and is chosen among its profiles", async () => {
    const { edits, user } = await inspect(step("agent", [["role", "builder"]]));
    const trigger = await control("Role: builder, Opus 5.6 · High, Claude Code");
    expect(trigger.querySelector('[data-face="fox"]')).toBeTruthy();
    expect(
      screen.getByText(
        "In payments-api it runs Opus 5.6. Another project can use other models without touching this workflow.",
      ),
    ).toBeTruthy();
    await user.click(trigger);
    expect(rows()).toEqual([
      "builder Latest Opus · High / true",
      "fixer Opus 5.5 · Medium / false",
      "reviewer Codex default · Medium / false",
    ]);
    const picker = within(screen.getByRole("dialog", { name: "Role" }));
    const reviewer = picker.getByRole("radio", { name: /^reviewer/ });
    expect(reviewer.querySelector('[data-face="owl"]')).toBeTruthy();
    expect(picker.getByRole("radio", { name: /^fixer/ }).querySelector("[data-face]")).toBeNull();
    expect(picker.getByText("Each project sets its models.")).toBeTruthy();
    const settings = picker.getByRole("link", { name: "Open Settings" });
    expect(settings.getAttribute("href")).toBe("/settings/execution?layer=project#profiles");
    await user.click(screen.getByRole("radio", { name: /^fixer/ }));
    expect(edits).toEqual([{ op: "set_key", node: "implement", key: "role", value: "fixer" }]);
    expect(screen.queryByRole("dialog"), "a pick closes it").toBeNull();
    expect(document.activeElement).toBe(trigger);
  });

  it("keeps a name the project does not have, and marks it", async () => {
    const { edits, user } = await inspect(step("tasks", [["role", "docs"]]));
    const trigger = await control("Role: docs, not in payments-api");
    expect(screen.queryByText(/Another project can use/)).toBeNull();
    await user.click(trigger);
    expect(rows()[0]).toBe("docs not in payments-api / true");
    await user.click(screen.getByRole("radio", { name: /^docs/ }));
    expect(edits, "the one in use changes nothing").toEqual([]);
  });

  it("is the one of the workflow when the step names none", async () => {
    const root: [string, string | null][] = [["defaults", '{"role": "fixer", "loads": "run"}']];
    const { edits, user } = await inspect(step("agent", [["role", null]]), { root });
    await user.click(
      await control("Role: fixer, the workflow's default, Opus 5.5 · Medium, Claude Code"),
    );
    expect(rows()).toHaveLength(3);
    await user.click(screen.getByRole("radio", { name: /^reviewer/ }));
    expect(edits).toEqual([{ op: "set_key", node: "implement", key: "role", value: "reviewer" }]);
  });

  it("goes back to the one of the workflow", async () => {
    const root: [string, string | null][] = [["defaults", '{"role": "fixer"}']];
    const { edits, user } = await inspect(step("agent", [["role", "builder"]]), { root });
    await user.click(await control(/^Role: builder/));
    expect(rows()[0]).toBe("Workflow default fixer / false");
    await user.click(screen.getByRole("radio", { name: /^Workflow default/ }));
    expect(edits).toEqual([{ op: "remove_key", node: "implement", key: "role" }]);
  });

  it("asks for one when neither the step nor the workflow names it", async () => {
    await inspect(step("agent", [["role", null]]));
    expect(await control("Role: Choose a role")).toBeTruthy();
  });

  it("says the name alone while the settings of the project are on their way", async () => {
    await inspect(step("agent", [["role", "builder"]]), { config: null });
    expect((await control("Role: builder")).querySelector("[data-face]")).toBeNull();
    expect(screen.queryByText(/not in payments-api/)).toBeNull();
  });

  it("cannot change in a workflow a person can only read", async () => {
    await inspect(step("agent", [["role", "builder"]]), { readOnly: true });
    expect(((await control(/^Role: builder/)) as HTMLButtonElement).disabled).toBe(true);
  });
});

describe("the reviewers of a step in Studio", () => {
  const REVIEW: [string, string | null][] = [
    ["role", null],
    ["roles", '["builder", "reviewer"]'],
  ];

  it("are chosen one by one", async () => {
    const { edits, user } = await inspect(step("agent", REVIEW));
    await control("Reviewer 1: builder, Opus 5.6 · High, Claude Code");
    expect(screen.getByText(/^In payments-api they run Opus 5.6 and GPT 6.3 Astra\./)).toBeTruthy();
    expect(screen.queryByRole("button", { name: /^Role:/ })).toBeNull();
    await user.click(await control(/^Reviewer 2: reviewer/));
    await user.click(screen.getByRole("radio", { name: /^fixer/ }));
    await user.click(await control("Remove reviewer builder"));
    await user.click(await control("Add reviewer"));
    await user.click(screen.getByRole("radio", { name: /^fixer/ }));
    const set = (value: string) => ({ op: "set_key", node: "implement", key: "roles", value });
    expect(edits).toEqual([
      set("[builder, fixer]"),
      set("[reviewer]"),
      set("[builder, reviewer, fixer]"),
    ]);
  });

  it("go with the last one, and the step has one role again", async () => {
    const only: [string, string | null][] = [
      ["role", null],
      ["roles", '["builder"]'],
    ];
    const { edits, user } = await inspect(step("agent", only));
    await user.click(await control("Remove reviewer builder"));
    expect(edits).toEqual([{ op: "remove_key", node: "implement", key: "roles" }]);
  });

  it.each([
    ["the one it names", "builder"],
    ["the workflow's default", null],
  ])("start from the role the step had, %s", async (_, role) => {
    const one: [string, string | null][] = [
      ["role", role],
      ["roles", null],
    ];
    const root: [string, string | null][] = [["defaults", '{"role": "builder"}']];
    const { edits, user } = await inspect(step("agent", one), { root });
    await user.click(await control("Add reviewer"));
    await user.click(screen.getByRole("radio", { name: /^reviewer/ }));
    expect(edits).toEqual([
      { op: "set_key", node: "implement", key: "roles", value: "[builder, reviewer]" },
      ...(role === null ? [] : [{ op: "remove_key", node: "implement", key: "role" }]),
    ]);
  });
});

describe("the default role of a workflow in Studio", () => {
  it("is chosen, and taken out, without the rest of its defaults", async () => {
    const root: [string, string | null][] = [["defaults", '{"role": "builder", "loads": "run"}']];
    const { edits, user } = await inspect(null, { root });
    await user.click(await control("Default role: builder, Opus 5.6 · High, Claude Code"));
    await user.click(screen.getByRole("radio", { name: /^fixer/ }));
    await user.click(await control(/^Default role: builder/));
    await user.click(screen.getByRole("radio", { name: /^None/ }));
    expect(edits).toEqual([
      { op: "set_default_role", role: "fixer" },
      { op: "set_default_role", role: null },
    ]);
  });

  it("is nobody until a person chooses", async () => {
    const { edits, user } = await inspect(null);
    await user.click(await control("Default role: None"));
    await user.click(screen.getByRole("radio", { name: /^builder/ }));
    expect(edits).toEqual([{ op: "set_default_role", role: "builder" }]);
  });
});

describe("workflow roles in Studio", () => {
  it("keeps the logical name and shows the binding the engine picks, even for a same-name profile", async () => {
    const { edits, user } = await inspect(step("agent", [["role", "reviewer"]]), {
      roles: ROLES,
    });
    const trigger = await control(/Role: reviewer Workflow GPT 5.3 Codex · High/);
    expect(trigger.getAttribute("aria-label")).toContain(trigger.textContent?.trim());
    expect(trigger.querySelector("[data-face]")).toBeNull();
    await user.click(trigger);
    expect(screen.getByText("Workflow roles")).toBeTruthy();
    expect(screen.getByText("Assigned roles")).toBeTruthy();
    expect(screen.getByText("Agent profiles")).toBeTruthy();
    expect(screen.getAllByRole("radio", { name: /^reviewer/ })).toHaveLength(1);
    expect(screen.getAllByRole("radio", { name: /^builder/ })).toHaveLength(1);
    expect(screen.getByRole("radio", { name: /^builder/ }).textContent).toContain("fixer");
    expect(document.activeElement).toBe(screen.getByRole("radio", { checked: true }));
    await user.keyboard("{ArrowDown}{Enter}");
    expect(edits).toEqual([{ op: "set_key", node: "implement", key: "role", value: "planner" }]);
    expect(document.activeElement).toBe(trigger);
  });

  it("keeps role names when the inherited default becomes the first reviewer", async () => {
    const root: [string, string | null][] = [["defaults", '{"role":"builder"}']];
    const { user, edits } = await inspect(step("agent", [["role", null]]), {
      roles: ROLES,
      root,
    });
    await control(/Role: builder Assigned Opus 5.5.*the workflow's default, assigned to fixer/);
    await user.click(await control("Add reviewer"));
    await user.click(screen.getByRole("radio", { name: /^reviewer/ }));
    expect(edits).toEqual([
      { op: "set_key", node: "implement", key: "roles", value: "[builder, reviewer]" },
    ]);
  });

  it("quotes a reviewer whose role name reads as a YAML scalar", async () => {
    const { user, edits } = await inspect(step("agent", [["role", "builder"]]), {
      roles: {
        ...ROLES,
        roles: { false: { cli: "codex", model: "gpt-5.3-codex" } },
        role_bindings: [{ role: "false", source: "workflow", agent_profile: "false" }],
      },
    });
    await user.click(await control("Add reviewer"));
    await user.click(screen.getByRole("radio", { name: /^false/ }));
    expect(edits[0]).toEqual({
      op: "set_key",
      node: "implement",
      key: "roles",
      value: '[builder, "false"]',
    });
  });

  it("marks a broken assignment and replaces it with a role name in defaults", async () => {
    const { user, edits } = await inspect(null, {
      roles: ROLES,
      root: [["defaults", '{"role":"auditor"}']],
    });
    await user.click(await control(/Default role: auditor Check role, assigned to gone/));
    const stale = screen.getByRole("radio", { name: /^auditor/ });
    expect(stale.textContent).toContain("Profile gone is missing.");
    expect(stale.getAttribute("aria-disabled")).toBe("true");
    await user.click(stale);
    expect(edits).toEqual([]);
    await user.click(screen.getByRole("radio", { name: /^reviewer/ }));
    expect(edits).toEqual([{ op: "set_default_role", role: "reviewer" }]);
  });

  it("offers workflow roles on tasks while the project catalog is unavailable", async () => {
    const { user, edits } = await inspect(step("tasks", [["role", null]]), {
      roles: {
        ...ROLES,
        role_bindings: [{ role: "reviewer", source: "workflow", agent_profile: "reviewer" }],
      },
      config: null,
    });
    await user.click(await control("Role: Choose a role"));
    expect(screen.getByRole("status").textContent).toContain("unavailable");
    expect(screen.queryByText("Agent profiles")).toBeNull();
    await user.click(screen.getByRole("radio", { name: /^reviewer/ }));
    expect(edits).toEqual([{ op: "set_key", node: "implement", key: "role", value: "reviewer" }]);
  });

  it("adds a default for a new role without replacing the defaults map or other properties", async () => {
    const { user, edits } = await inspect(null, { roles: ROLES });
    await user.click(await control("Add role"));
    const name = screen.getByRole("textbox", { name: "Role name" });
    expect(document.activeElement).toBe(name);
    expect((await control(/^Default role:/)).hasAttribute("disabled")).toBe(true);
    await user.type(name, "Bad Name");
    expect(screen.getByRole("alert").textContent).toMatch(/lowercase/);
    await user.clear(name);
    await user.type(name, "reviewer");
    expect(screen.getByRole("alert").textContent).toMatch(/already/);
    await user.clear(name);
    await user.type(name, "writer");
    await user.selectOptions(screen.getByLabelText("CLI"), "claude");
    const model = screen.getByLabelText("Model ID") as HTMLInputElement;
    expect(model.list?.querySelector('[value="claude-opus-5-6"]')).toBeTruthy();
    await user.type(model, "claude-opus-5-6");
    await user.selectOptions(screen.getByLabelText("Effort"), "max");
    await user.selectOptions(screen.getByLabelText("CLI"), "codex");
    expect(model.value).toBe("");
    expect(screen.queryByRole("option", { name: "Max" })).toBeNull();
    await user.type(model, "gpt-5.3-codex");
    await user.selectOptions(screen.getByLabelText("Effort"), "high");
    await user.click(await control("Create role"));
    expect(edits).toEqual([
      {
        op: "set_role",
        role: "writer",
        agent_profile: { cli: "codex", model: "gpt-5.3-codex", effort: "high" },
      },
    ]);
    expect(document.activeElement).toBe(await control("Add role"));
  });

  it("edits the portable default even where an assignment overrides it, and removes only this role", async () => {
    const { user, edits } = await inspect(null, { roles: ROLES });
    await user.click(await control("Edit role builder"));
    expect((screen.getByLabelText("Model ID") as HTMLInputElement).value).toBe("gpt-5.3-codex");
    expect((await control("Apply")).hasAttribute("disabled")).toBe(true);
    await user.selectOptions(screen.getByLabelText("Effort"), "high");
    await user.click(await control("Apply"));
    await user.click(await control("Remove role reviewer"));
    expect(document.activeElement).toBe(await control("Add role"));
    expect(edits).toEqual([
      {
        op: "set_role",
        role: "builder",
        agent_profile: { cli: "codex", model: "gpt-5.3-codex", effort: "high" },
      },
      { op: "set_role", role: "reviewer", agent_profile: null },
    ]);
  });

  it("keeps an invalid draft available to fix, and cancels it with Escape", async () => {
    const { user, edits } = await inspect(null, { roles: ROLES, acceptsEdit: false });
    const edit = await control("Edit role reviewer");
    await user.click(edit);
    await user.selectOptions(screen.getByLabelText("Effort"), "");
    await user.clear(screen.getByLabelText("Model ID"));
    await user.type(screen.getByLabelText("Model ID"), "auto{Enter}");
    expect(edits).toEqual([
      { op: "set_role", role: "reviewer", agent_profile: { cli: "codex", model: "auto" } },
    ]);
    expect((screen.getByLabelText("Model ID") as HTMLInputElement).value).toBe("auto");
    await user.keyboard("{Escape}");
    expect(screen.queryByLabelText("Model ID")).toBeNull();
    expect(document.activeElement).toBe(edit);
  });

  it("shows the saved models in a read-only workflow without editing controls", async () => {
    await inspect(null, { roles: ROLES, readOnly: true });
    expect(screen.getByText(/gpt-5.3-codex · High/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: /^(Add|Edit|Remove) role/ })).toBeNull();
  });
});
