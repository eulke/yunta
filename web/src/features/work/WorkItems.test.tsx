// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ActiveProjectProvider } from "../../lib/project";
import { yuntaClient } from "../../protocol/client";
import type { WorkItem, WorkSubmitParams } from "../../protocol/generated";
import { WorkItems } from "./WorkItems";

afterEach(() => {
  cleanup();
  window.localStorage.clear();
  vi.restoreAllMocks();
});

const item: WorkItem = {
  workspace: "shop",
  id: "item-1",
  workflow: "release",
  request: "Ship the fix",
  choices: [],
  actor: "alice",
  status: "ready",
  project: "api",
  can_respond: true,
};

function renderItems(items: WorkItem[], failFirst = false) {
  window.localStorage.setItem(
    "yunta.web.workspaceProject",
    JSON.stringify({ activeWorkspace: "shop", activeProject: "api" }),
  );
  const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
    if (method === "workspace.list")
      return {
        can_manage: false,
        items: [
          {
            id: "shop",
            name: "Shop",
            projects: ["api", "manual"],
            members: [
              { subject: "alice", project: "api", access: "run" },
              { subject: "alice", project: "manual", access: "read" },
            ],
            available_operations: ["refunds"],
          },
        ],
      } as never;
    if (method === "workflow.list") return { items: [{ name: "release" }] } as never;
    if (method === "work.list") return { items } as never;
    if (method === "work.submit" && failFirst) {
      failFirst = false;
      throw new Error("Delivery uncertain");
    }
    if (method === "work.submit" || method === "work.respond") return item as never;
    if (method === "run.preflight")
      return {
        workflow: "release",
        ok: true,
        base_sha: "abc",
        errors: [],
        warnings: [],
        target: {
          workspace: "shop",
          project_id: "api",
          repository: "shop/api",
          repository_id: "test",
          dynamic_scope: false,
          writable_paths: ["src/**"],
          changed_paths: [],
        },
      } as never;
    throw new Error(`Unexpected method ${method}`);
  });
  render(
    <QueryClientProvider
      client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
    >
      <ActiveProjectProvider>
        <WorkItems canRun />
      </ActiveProjectProvider>
    </QueryClientProvider>,
  );
  return call;
}

describe("Work items", () => {
  it("submits a standalone published operation without a local project or hidden owner target, preserving retries", async () => {
    const call = renderItems([], true);
    fireEvent.click(await screen.findByRole("button", { name: "New work item" }));
    const dialog = within(screen.getByRole("dialog"));
    expect(dialog.queryByRole("option", { name: "manual" })).toBeNull();
    fireEvent.change(dialog.getByLabelText("Team operation"), { target: { value: "refunds" } });
    expect(dialog.queryByLabelText("Target project")).toBeNull();
    fireEvent.change(dialog.getByLabelText("Request"), { target: { value: "Refund purchase" } });
    fireEvent.click(dialog.getByText("Submit request"));
    expect(await dialog.findByText("Delivery uncertain")).toBeTruthy();
    fireEvent.click(dialog.getByText("Submit request"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    const submissions = call.mock.calls
      .filter(([m]) => m === "work.submit")
      .map(([, params]) => params as WorkSubmitParams);
    expect(submissions).toHaveLength(2);
    expect(submissions[0]).toEqual(submissions[1]);
    expect(submissions[0]).toEqual({
      workspace: "shop",
      workflow: "",
      request: "Refund purchase",
      operation: "refunds",
      idempotency_key: expect.any(String),
    });
    expect(call).not.toHaveBeenCalledWith("run.start", expect.anything());
  });

  it("keeps the local continuation explicit when another team acts first", async () => {
    const call = renderItems([]);
    fireEvent.click(await screen.findByRole("button", { name: "New work item" }));
    fireEvent.change(screen.getByLabelText("Team operation"), { target: { value: "refunds" } });
    fireEvent.click(screen.getByLabelText(/Continue with a local workflow/));
    fireEvent.change(screen.getByLabelText("Local workflow"), { target: { value: "release" } });
    fireEvent.change(screen.getByLabelText("Request"), { target: { value: "Refund and release" } });
    fireEvent.click(screen.getByText("Submit request"));
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("work.submit", {
        workspace: "shop",
        workflow: "release",
        request: "Refund and release",
        operation: "refunds",
        project: "api",
        idempotency_key: expect.any(String),
      }),
    );
  });

  it("offers only the server choices, with no approval buttons for the requester", async () => {
    const call = renderItems([
      {
        ...item,
        status: "needs_selection",
        project: undefined,
        choices: ["api", "web"],
        suggested_project: "api",
      },
      { ...item, id: "item-2", status: "requested", can_respond: false, operation: "refunds" },
    ]);
    expect(await screen.findByRole("button", { name: "Select api (suggested)" })).toBeTruthy();
    expect(call).not.toHaveBeenCalledWith("work.respond", expect.anything());
    fireEvent.click(await screen.findByRole("button", { name: "Select web" }));
    expect(screen.queryByText("Review request")).toBeNull();
    expect(screen.queryByText("Select manual")).toBeNull();
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("work.respond", {
        id: item.id,
        action: "select",
        project: "web",
      }),
    );
    expect(call).not.toHaveBeenCalledWith("run.start", expect.anything());
  });

  it.each([
    ["requested", "Review request", "Accept and run", "accept"],
    ["requested", "Review request", "Decline", "decline"],
    ["ready", "Review and start", "Start run", "start"],
  ] as const)("reviews %s work before %s and %s", async (status, prompt, button, action) => {
    const call = renderItems([{ ...item, status, operation: "refunds" }]);
    fireEvent.click(await screen.findByRole("button", { name: prompt }));
    expect(await screen.findByText("shop/api")).toBeTruthy();
    expect(screen.getByText("src/**")).toBeTruthy();
    expect(call).toHaveBeenCalledWith("run.preflight", {
      project: "api",
      workspace: "shop",
      workflow: "release",
      mode: "readiness",
    });
    expect(call).not.toHaveBeenCalledWith("work.respond", expect.anything());
    fireEvent.click(screen.getByRole("button", { name: button }));
    await waitFor(() => expect(call).toHaveBeenCalledWith("work.respond", { id: item.id, action }));
  });
});
