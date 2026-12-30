// @vitest-environment jsdom
// What a person reads and writes of a rule: the bridges, the facts and the labels the server
// describes, and the ones nobody does.
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type { AutomationRule, KnownBridge } from "../../protocol/generated";
import {
  type AutomationRuleDraft,
  AutomationRuleFields,
  AutomationRuleLine,
  createEmptyAutomationDraft,
  toAutomationDraft,
  toAutomationRulePayload,
  validateAutomationDraft,
} from "./automationRules";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const TRACKER: KnownBridge = {
  name: "tracker",
  title: "Acme Tracker",
  version: "2.0.0",
  facts: {
    board: { title: "Board", example: "PAY", hint: "The letters before the number." },
    kind: { title: "Kind", example: "Bug" },
  },
};

function Form({
  initial,
  onDraft,
}: {
  initial: AutomationRuleDraft;
  onDraft: (draft: AutomationRuleDraft) => void;
}) {
  const [draft, setDraft] = useState(initial);
  return (
    <AutomationRuleFields
      draft={draft}
      workspace="payments"
      organization="acme"
      projects={["api", "web"]}
      workflows={[]}
      datalistId="workflows"
      onChange={(patch) => {
        setDraft({ ...draft, ...patch });
        onDraft({ ...draft, ...patch });
      }}
    />
  );
}

/** A form for `rule` on a server that knows `bridges`. Gives what a save would send. */
async function form(
  rule: AutomationRule | null,
  bridges: readonly KnownBridge[],
  catalog?: unknown,
) {
  vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
    if (method === "bridge.list") return { items: bridges } as never;
    if (method === "connector.list" && catalog) return catalog as never;
    throw new YuntaRpcError({ code: "not_found", problem: `no ${method}` });
  });
  let held: AutomationRuleDraft = rule ? toAutomationDraft(rule) : createEmptyAutomationDraft();
  render(
    <QueryClientProvider client={new QueryClient()}>
      <Form
        initial={held}
        onDraft={(draft) => {
          held = draft;
        }}
      />
    </QueryClientProvider>,
  );
  if (bridges[0]) await screen.findByRole("option", { name: bridges[0].title });
  return () => toAutomationRulePayload(held);
}

const write = (label: string, value: string) =>
  fireEvent.change(screen.getByLabelText(label), { target: { value } });
const press = (name: string) => fireEvent.click(screen.getByRole("button", { name }));

describe("the form of a rule", () => {
  it("chooses a linked source by name and writes the provider and exact fact for this project", async () => {
    const target = { workspace: "payments", project: "api" };
    const other = { workspace: "ops", project: "api" };
    const web = { workspace: "payments", project: "web" };
    const account = (id: string, state = "running") => ({
      id,
      state,
      permissions: { edit_routes: true },
      policy: {
        routes: {
          north: { kind: "projects", items: [target] },
          east: { kind: "teams", items: ["frontend"] },
          other: { kind: "projects", items: [other] },
        },
        sources: [
          {
            id: "north",
            title: "Northern Board",
            facts: { board: id === "yc-east" ? "TAX" : "NTH" },
          },
          { id: "east", title: "Eastern Board", facts: { board: "EST" } },
          { id: "other", title: "Operations", facts: { board: "OPS" } },
          { id: "unlinked", title: "Unlinked", facts: { board: "PRIVATE" } },
        ],
      },
    });
    const catalog = {
      organization: "acme",
      catalog: { targets: [target, other, web], teams: [{ id: "frontend", targets: [web] }] },
      items: [
        {
          allowed: true,
          description: { name: "tracker", title: "Acme Tracker" },
          connections: [account("yc-west"), account("yc-east", "suspended")],
        },
      ],
    };
    const saved = await form(null, [{ ...TRACKER, name: "yc-west" }], catalog);
    await screen.findByRole("option", { name: "Acme Tracker" });
    write("Where it comes from", "tracker");
    write("Project (optional)", "api");
    press("Add Board");
    const input = await screen.findByRole("combobox", { name: "Board" });
    fireEvent.focus(input);
    const results = within(screen.getByRole("listbox"));
    expect(results.getAllByRole("option")).toHaveLength(1);
    expect(results.getByText("Northern Board")).toBeTruthy();
    write("Board", "nOrTh");
    fireEvent.keyDown(input, { key: "ArrowDown" });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(saved()).toMatchObject({ source: "tracker", conditions: { facts: { board: "NTH" } } });
    write("Project (optional)", "web");
    fireEvent.focus(input);
    expect(screen.queryByText("Northern Board")).toBeNull();
    fireEvent.click(screen.getByRole("option", { name: /Eastern Board/ }));
    expect(saved().conditions?.facts).toEqual({ board: "EST" });
    write("Board", "E*");
    fireEvent.keyDown(input, { key: "Escape" });
    expect(saved().conditions?.facts).toEqual({ board: "E*" });
    expect(screen.queryByRole("listbox")).toBeNull();
    expect(
      vi
        .mocked(yuntaClient.call)
        .mock.calls.filter(([m]) => m === "connector.list")
        .map(([, p]) => p),
    ).toEqual([{ organization: "acme" }]);
  });

  it("navigates a long list with the keyboard and searches all pages by title or fact", async () => {
    const target = { workspace: "payments", project: "api" };
    const sources = Array.from({ length: 170 }, (_, i) => ({
      id: String(i),
      title: `Board number ${i}`,
      facts: { board: `ACME-${i}` },
    }));
    const saved = await form(null, [TRACKER], {
      organization: "acme",
      catalog: { targets: [target], teams: [] },
      items: [
        {
          allowed: true,
          description: TRACKER,
          connections: [
            {
              id: "yc-west",
              state: "running",
              permissions: { edit_routes: true },
              policy: {
                sources,
                routes: Object.fromEntries(
                  sources.map(({ id }) => [id, { kind: "projects", items: [target] }]),
                ),
              },
            },
          ],
        },
      ],
    });
    write("Where it comes from", "tracker");
    press("Add Board");
    const input = await screen.findByRole("combobox", { name: "Board" });
    fireEvent.focus(input);
    const list = within(screen.getByRole("listbox"));
    const firstPage = list.getAllByRole("option");
    expect(firstPage.length).toBeLessThan(sources.length);
    for (let i = 0; i <= firstPage.length; i++) fireEvent.keyDown(input, { key: "ArrowDown" });
    const next = list.getByRole("option", { name: new RegExp(`ACME-${firstPage.length}$`) });
    expect(input.getAttribute("aria-activedescendant")).toBe(next.id);
    fireEvent.keyDown(input, { key: "Enter" });
    expect(saved().conditions?.facts).toEqual({ board: `ACME-${firstPage.length}` });
    write("Board", "acme-169");
    fireEvent.click(screen.getByRole("option", { name: /Board number 169/ }));
    expect(saved().conditions?.facts).toEqual({ board: "ACME-169" });
  });

  it("keeps manual values when a connector catalog belongs to another organization", async () => {
    const saved = await form(null, [TRACKER], {
      organization: "other",
      catalog: { targets: [], teams: [] },
      items: [
        {
          allowed: true,
          description: { name: "other", title: "Another company" },
          connections: [],
        },
      ],
    });
    write("Where it comes from", "tracker");
    press("Add Board");
    expect(screen.queryByText("Another company")).toBeNull();
    expect(screen.queryByRole("combobox", { name: "Board" })).toBeNull();
    write("Board", "OPS-*");
    expect(saved().conditions?.facts).toEqual({ board: "OPS-*" });
  });

  it("shows a source, a fact and a label nobody describes, and saves them unchanged", async () => {
    const rule: AutomationRule = {
      id: "night-calls",
      source: "pager",
      pattern: "down*",
      project: "api",
      workflow: "triage",
      enabled: false,
      conditions: { labels: ["Sev 1"], facts: { rota: "night", site: "eu" } },
    };
    const saved = await form(rule, [TRACKER]);
    expect(screen.getByLabelText<HTMLInputElement>("Name of the source").value).toBe("pager");
    expect(screen.getByLabelText<HTMLInputElement>("Label").value).toBe("Sev 1");
    expect(screen.getByLabelText<HTMLInputElement>("rota").value).toBe("night");
    expect(screen.getByLabelText<HTMLInputElement>("site").value).toBe("eu");
    expect(saved()).toEqual(rule);

    write("rota", "day");
    expect(saved()).toEqual({
      ...rule,
      conditions: { labels: ["Sev 1"], facts: { rota: "day", site: "eu" } },
    });
  });

  it("offers the facts of the bridge it is for, with its words, and takes any other", async () => {
    const saved = await form(null, [TRACKER]);
    expect(screen.queryByRole("button", { name: "Add Board" })).toBeNull();
    write("Where it comes from", "tracker");
    press("Add Board");
    expect(screen.getByLabelText<HTMLInputElement>("Board").placeholder).toBe("PAY");
    expect(screen.getByText("The letters before the number.")).toBeTruthy();
    // A request has one value of a fact.
    expect(screen.queryByRole("button", { name: "Add Board" })).toBeNull();
    write("Board", "PAY");
    press("Add another fact");
    write("Name of the fact", "severity");
    write("Value of the fact", "high");
    press("Add label");
    write("Label", "bug");
    write("Automation ID", "pay");
    write("Text", "*");
    write("Project (optional)", "api");
    write("Workflow (optional)", "triage");
    expect(saved()).toEqual({
      id: "pay",
      source: "tracker",
      pattern: "*",
      project: "api",
      workflow: "triage",
      enabled: true,
      conditions: { labels: ["bug"], facts: { board: "PAY", severity: "high" } },
    });
  });

  it("says what a rule does without a workflow, and without a project", async () => {
    const saved = await form(null, []);
    expect(screen.getByText(/The requester chooses the project/)).toBeTruthy();
    write("Project (optional)", "web");
    expect(screen.getByText(/Matching requests go to web/)).toBeTruthy();
    write("Automation ID", "the-rest");
    write("Text", "*");
    expect(screen.queryByRole("alert")).toBeNull();
    expect(saved()).toEqual({ id: "the-rest", pattern: "*", project: "web", enabled: true });
  });

  it("asks for no fact on a server that knows no bridge", async () => {
    await form(null, []);
    expect(screen.getByRole("button", { name: "Add label" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: /fact/ })).toBeNull();
    expect(
      within(screen.getByLabelText("Where it comes from"))
        .getAllByRole("option")
        .map((option) => option.textContent),
    ).toEqual(["Anywhere", "Yunta (somebody writes it here)", "Another name…"]);
  });
});

describe("a rule the server would refuse", () => {
  // `crates/domain/src/routing.rs` and `crates/domain/src/workspaces.rs` decide.
  const starts: AutomationRule = {
    id: "bugs",
    pattern: "refund*",
    project: "api",
    workflow: "triage",
    enabled: true,
  };
  const { workflow: _, ...byDefault } = starts;
  const problem = (rule: AutomationRule) =>
    validateAutomationDraft(toAutomationDraft(rule), ["api"]);

  it.each<[string, AutomationRule]>([
    ["starts work", starts],
    [
      "starts work for any text of a label",
      { ...starts, pattern: "*", conditions: { labels: ["bug"] } },
    ],
    [
      "starts work for any text of a fact",
      { ...starts, pattern: "* ?", conditions: { facts: { room: "C1" } } },
    ],
    ["is a default for anything", { ...byDefault, pattern: "*" }],
    ["is a default without a project", { id: "rest", pattern: "*", enabled: true }],
    ["is of a bridge nobody knows", { ...starts, source: "pager" }],
    ["is of what somebody writes here", { ...starts, source: "workspace" }],
    ["has a long text", { ...starts, pattern: "x".repeat(256) }],
  ])("takes one that %s", (_name, rule) => {
    expect(problem(rule)).toBeNull();
  });

  it.each<[string, AutomationRule]>([
    ["has no ID", { ...starts, id: "" }],
    ["has an ID of capitals", { ...starts, id: "Bugs" }],
    ["has no text", { ...starts, pattern: "" }],
    ["has a text over the limit", { ...starts, pattern: "ñ".repeat(129) }],
    ["is of a source that is no name", { ...starts, source: "Acme Tracker" }],
    ["goes to a project of another workspace", { ...byDefault, project: "web" }],
    ["starts work nowhere", { id: "bugs", pattern: "refund", workflow: "triage", enabled: true }],
    ["starts work for any request", { ...starts, pattern: "* ?" }],
    ["asks for an empty label", { ...starts, conditions: { labels: [""] } }],
    ["asks for a label twice", { ...starts, conditions: { labels: ["bug", "BUG"] } }],
    ["asks for a fact that is no name", { ...starts, conditions: { facts: { Room: "C1" } } }],
    ["asks for a fact of nothing", { ...starts, conditions: { facts: { room: "" } } }],
  ])("refuses one that %s", (_name, rule) => {
    expect(problem(rule)).not.toBeNull();
  });

  it("refuses one that asks for a fact twice, and loses neither", () => {
    const row = { name: "room", named: true };
    const facts = [
      { ...row, key: 0, value: "C1" },
      { ...row, key: 1, value: "C2" },
    ];
    expect(validateAutomationDraft({ ...toAutomationDraft(starts), facts }, ["api"])).toBe(
      "Ask for each fact once.",
    );
  });
});

describe("a rule in the list", () => {
  const line = (rule: AutomationRule, bridges: readonly KnownBridge[] = [TRACKER]) =>
    render(<AutomationRuleLine rule={rule} bridges={bridges} />).container.textContent;

  it("says where requests come from, what it asks of them and where it leads", () => {
    const rule: AutomationRule = {
      id: "pay",
      source: "tracker",
      pattern: "refund*",
      project: "api",
      workflow: "triage",
      enabled: true,
      conditions: { labels: ["bug"], facts: { board: "PAY" } },
    };
    expect(line(rule)).toBe("payAcme Trackerrefund*label: bugboard: PAYgoes toapi / triage");
    expect(screen.getByText("board: PAY").title).toBe("Board");
    cleanup();
    expect(line(rule, [])).toContain("paytrackerrefund*");
  });

  it("reads as a default without a workflow", () => {
    expect(line({ id: "rest", pattern: "*", enabled: false })).toBe(
      "restDisabledAnywhere*goes tothis workspaceDefault",
    );
  });
});
