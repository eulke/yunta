// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { ActiveProjectProvider } from "../../lib/project";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import { PROTOCOL_VERSION, type RunView, type VerifyReport } from "../../protocol/generated";
import { WORKFLOW_BUILDER } from "../workflowBuilder";
import { SCRIPT } from "./runWindowScript";
import { useWorkflowDraft } from "./useWorkflowDraft";
import { WorkflowResult } from "./WorkflowDraftSave";

const digest = `sha256:${"1".repeat(64)}`;
const run: RunView = {
  ...SCRIPT.run,
  workflow: WORKFLOW_BUILDER,
  project: "api",
  target: {
    project_id: "api",
    repository_id: "api",
    workspace: "team",
    changed_paths: [],
    writable_paths: [],
    dynamic_scope: false,
  },
  revision: 42,
  status: "finished",
  receipt: digest,
};
const source = "version: 1\r\nnodes:\r\n  test: { kind: command, script: make test }\r\n";
const report = {
  ok: true,
  reasons: [],
  run_id: run.id,
  receipt_digest: digest,
  receipt: {
    run: run.id,
    through: 41,
    created_at: 0,
    log_digest: digest,
    spent: [],
    workflow_outputs: { workflow: source },
  },
} satisfies VerifyReport;

afterEach(() => {
  cleanup();
  window.localStorage.removeItem("yunta.web.activeProject");
  vi.restoreAllMocks();
});

function Outcome() {
  const builder = useWorkflowDraft(run);
  if (!builder.draft || builder.query.isFetching) return null;
  return (
    <>
      <p>Draft checked</p>
      <WorkflowResult builder={builder} />
    </>
  );
}

function open(access: "run" | "read" = "run") {
  window.localStorage.setItem("yunta.web.activeProject", "another-project");
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue({
    protocol_version: PROTOCOL_VERSION,
    server_version: "0.1.0",
    capabilities: ["web", "remote"],
    role: "runner",
    actor_id: "alex",
  });
  const verify = vi.fn((): VerifyReport => report);
  const check = vi.fn(() => ({ ok: true, diagnostics: [] as { message: string; fix: string }[] }));
  const save = vi.fn((name: string) => ({
    name,
    place: { kind: "other_project", project: "api" },
    revision: "draft-pr#9:abcdef",
  }));
  const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
    switch (method) {
      case "daemon.status":
        return { live_runs: 0, waiting_runs: 0 } as never;
      case "workspace.list":
        return {
          items: [
            {
              id: "team",
              name: "Team",
              projects: ["api"],
              project_access: { api: access },
              members: [],
            },
          ],
        } as never;
      case "run.events":
        return { items: [] } as never;
      case "run.verify":
        return verify() as never;
      case "workflow.list":
        return { items: [] } as never;
      case "workflow.check":
        return check() as never;
      case "workflow.save":
        return save((params as { name: string }).name) as never;
      default:
        throw new Error(`Unexpected ${method}`);
    }
  });
  const queries = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <QueryClientProvider client={queries}>
      <ActiveProjectProvider>
        <Outcome />
      </ActiveProjectProvider>
    </QueryClientProvider>,
  );
  return { verify, check, save, call };
}

async function submit(name = "review-tests") {
  const input = await screen.findByRole("textbox", { name: "Workflow name" });
  fireEvent.change(input, { target: { value: name } });
  fireEvent.click(screen.getByRole("button", { name: "Save for review" }));
}

it("saves only in the run's project and reports the remote draft without offering to run it", async () => {
  const { call, save } = open();
  await submit();
  expect((await screen.findByRole("status")).textContent).toContain(
    "Draft pull request #9 is open for review-tests.",
  );
  expect(screen.queryByRole("link")).toBeNull();
  expect(call).toHaveBeenCalledWith("workflow.check", { project: "api", source });
  expect(call).toHaveBeenCalledWith("workflow.save", {
    name: "review-tests",
    place: { kind: "other_project", project: "api" },
    expected: { kind: "absent" },
    source,
  });
  expect(save).toHaveBeenCalledOnce();
});

it("refuses to save a different workflow when the receipt changes under the reader", async () => {
  const { verify, save } = open();
  await screen.findByRole("textbox", { name: "Workflow name" });
  verify.mockReturnValue({
    ...report,
    receipt: { ...report.receipt, workflow_outputs: { workflow: `${source}# changed` } },
  });
  await submit();
  expect((await screen.findByRole("alert")).textContent).toContain("does not match");
  expect(save).not.toHaveBeenCalled();
});

it("checks the project again before writing and allows a retry after a name collision", async () => {
  const { check, save } = open();
  await screen.findByRole("textbox", { name: "Workflow name" });
  check.mockReturnValueOnce({
    ok: false,
    diagnostics: [{ message: "Missing agent profile.", fix: "Configure it." }],
  });
  await submit();
  expect((await screen.findByRole("alert")).textContent).toContain(
    "Missing agent profile. Configure it.",
  );
  expect(save).not.toHaveBeenCalled();
  save.mockImplementationOnce(() => {
    throw new YuntaRpcError({
      code: "conflict",
      rule: "already_exists",
      problem: "The name is taken.",
    });
  });
  await submit();
  await screen.findByText(/this name already exists/);
  expect(screen.getByRole("button", { name: "Save for review" }).hasAttribute("disabled")).toBe(
    true,
  );
  await submit("another-name");
  expect((await screen.findByRole("status")).textContent).toContain("another-name");
  expect(save.mock.calls).toEqual([["review-tests"], ["another-name"]]);
});

it("keeps a readable workflow read-only when the project grants no run access", async () => {
  const { check, save } = open("read");
  await waitFor(() => expect(check).toHaveBeenCalled());
  await screen.findByText("Draft checked");
  expect(screen.queryByRole("textbox")).toBeNull();
  expect(screen.queryByRole("button")).toBeNull();
  expect(save).not.toHaveBeenCalled();
});
