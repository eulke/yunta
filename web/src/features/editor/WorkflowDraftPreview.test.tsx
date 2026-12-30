// @vitest-environment jsdom
import { readFileSync } from "node:fs";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeAll, expect, it } from "vitest";
import { setDomainWasmEngineForTest } from "../../lib/domainWasm";
import { initSync, parse_and_check_workflow } from "../../wasm/yunta_domain_wasm.js";
import { WorkflowDraftPreview } from "./WorkflowDraftPreview";

const source = `# Keep this comment.
version: 1
nodes:
  run-tests:
    kind: command
    script: make test
    on_failure: { command: ask }
  review:
    kind: gate
    ask: always
    after: [run-tests]
    message: Do the tests cover what you need?
    options:
      - { id: accept, label: Accept }
      - { id: rerun, label: Check again, to: run-tests, max: 2 }
`;

beforeAll(() => {
  initSync({ module: readFileSync("src/wasm/yunta_domain_wasm_bg.wasm") });
});

afterEach(() => {
  cleanup();
  setDomainWasmEngineForTest(null);
});

function preview(text = source) {
  setDomainWasmEngineForTest({
    parseAndCheckWorkflow: (yaml) => JSON.parse(parse_and_check_workflow(yaml)),
    applyWorkflowEdit: () => {
      throw new Error("A preview cannot change the source");
    },
    previewWorkspaceNaming: () => ({ ok: false }),
  });
  const client = new QueryClient();
  const view = (source: string) => (
    <QueryClientProvider client={client}>
      <WorkflowDraftPreview source={source} status={<span>Review pending</span>} />
    </QueryClientProvider>
  );
  const { rerender } = render(view(text));
  const user = userEvent.setup();
  return {
    replace: (value: string) => rerender(view(value)),
    click: (name: string | RegExp) => user.click(screen.getByRole("button", { name })),
  };
}

it("shows the command, review choice, loop bound and exact original YAML", async () => {
  const { click } = preview();
  await screen.findByText("make test");
  screen.getByText("Review pending");
  screen.getByText("Check again");
  screen.getByText("Up to 2 times");
  await click("Steps");
  screen.getByText("Do the tests cover what you need?");
  screen.getByText(/ask for help/i);
  await click("YAML");
  expect(screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Workflow YAML" }).value).toBe(
    source,
  );
  await click("Copy YAML");
  expect(await navigator.clipboard.readText()).toBe(source);
  screen.getByRole("button", { name: "Download YAML" });
});

it("walks local alternatives within the declared limit and resets for a revision", async () => {
  const { click, replace } = preview();
  await screen.findByText("make test");
  await click("Try a case");
  screen.getByText(/local preview/i);
  await click("If it fails");
  screen.getByText(/ask for help/i);
  await click("Start over");
  for (const remaining of [2, 1]) {
    await click("If it passes");
    await click(new RegExp(`Check again.*${remaining} left`));
  }
  await click("If it passes");
  expect(screen.getByRole("button", { name: /Check again/ }).getAttribute("aria-disabled")).toBe(
    "true",
  );
  await click(/Check again/);
  expect(screen.queryByRole("button", { name: "If it passes" })).toBeNull();
  await click("Accept");
  screen.getByText(/end of this path/i);
  replace(source.replace("make test", "make lint"));
  screen.getByText("make lint");
  screen.getByRole("button", { name: "Try a case" });
  expect(screen.queryByText(/end of this path/i)).toBeNull();
});

it("keeps access, scope and failure behavior beside the step that declares them", async () => {
  const { click } = preview(`version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  revise:
    kind: agent
    prompt: Fix docs.
    scope: ["docs/**"]
    permissions: edit
    network: none
    on_failure: { session: { retry: 1 } }
`);
  await screen.findByText("Fix docs.");
  await click("Steps");
  const steps = within(screen.getByRole("list", { name: "Workflow steps" }));
  steps.getByText(/docs\/\*\*/);
  steps.getByText("edit");
  steps.getByText("none");
  steps.getByText(/retry.*1 time/i);
});

it("keeps malformed YAML intact with a useful line diagnostic", async () => {
  const broken = "version: 1\nnodes:\n  bad:\n    kind: unknown";
  const { click } = preview(broken);
  await screen.findByText(/line 4/i);
  expect(screen.queryByRole("button", { name: "Try a case" })).toBeNull();
  await click("YAML");
  expect(screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Workflow YAML" }).value).toBe(
    broken,
  );
});

it("leaves disconnected steps to the engine instead of inventing a sequence", async () => {
  const { click, replace } = preview();
  await screen.findByText("make test");
  await click("Steps");
  replace(source.replace("    after: [run-tests]\n", ""));
  await click("Try a case");
  screen.getByText(/needs the engine to choose a path/);
  expect(screen.queryByRole("button", { name: "If it passes" })).toBeNull();
});

it("follows the declared return across steps and shows workflow failure defaults", async () => {
  const { click } = preview(
    source
      .replace("nodes:", 'defaults: { on_failure: { "*": ask } }\nnodes:')
      .replace(
        "    on_failure: { command: ask }",
        "  report:\n    kind: command\n    script: make report\n    after: [run-tests]",
      )
      .replace("    ask: always\n    after: [run-tests]", "    ask: always\n    after: [report]")
      .replace(
        "label: Check again, to: run-tests, max: 2",
        "label: Repeat report, to: report, max: 1",
      ),
  );
  await screen.findByText("make report");
  await click("Try a case");
  await click("If it passes");
  await click("If it passes");
  await click(/Repeat report.*1 left/);
  expect(document.activeElement?.textContent).toBe("Report");
  await click("If it fails");
  screen.getByText("On failure, ask for help.");
});
