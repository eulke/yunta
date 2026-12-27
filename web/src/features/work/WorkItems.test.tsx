// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ActiveProjectProvider } from "../../lib/project";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import {
  type InitializeResult,
  PROTOCOL_VERSION,
  type WorkItem,
  type WorkSubmitParams,
  type Workspace,
} from "../../protocol/generated";
import { WorkItems } from "./WorkItems";

const RUNNER_INIT: InitializeResult = {
  protocol_version: PROTOCOL_VERSION,
  server_version: "0.1.0",
  capabilities: ["web"],
  role: "runner",
  actor_id: "alice",
};

const VIEWER_INIT: InitializeResult = {
  protocol_version: PROTOCOL_VERSION,
  server_version: "0.1.0",
  capabilities: ["web"],
  role: "viewer",
  actor_id: "alice",
};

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

function renderItems(items: WorkItem[], failFirst: boolean | YuntaRpcError = false) {
  window.localStorage.setItem(
    "yunta.web.workspaceProject",
    JSON.stringify({ activeWorkspace: "shop", activeProject: "api" }),
  );
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue(RUNNER_INIT);
  const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
    if (method === "workspace.list")
      return {
        can_manage: false,
        items: [
          {
            id: "shop",
            name: "Shop",
            projects: ["api", "manual"],
            project_access: { api: "run", manual: "read" },
            members: [
              { subject: "alice", project: "api", access: "run" },
              { subject: "alice", project: "manual", access: "read" },
            ],
            available_contracts: [
              { name: "refunds", inputs: ["order-id", "reason"], outputs: ["refund-id"] },
            ],
            available_operations: ["refunds"],
          },
        ],
      } as never;
    if (method === "workflow.list") return { items: [{ name: "release" }] } as never;
    if (method === "work.list") return { items } as never;
    if (method === "bridge.list")
      return { items: [{ name: "tracker", title: "Acme Tracker", version: "2.0.0" }] } as never;
    if (method === "work.submit" && failFirst) {
      const failure = failFirst === true ? new Error("Delivery uncertain") : failFirst;
      failFirst = false;
      throw failure;
    }
    if (method === "work.submit" || method === "work.respond") return item as never;
    if (method === "run.preflight")
      return {
        mode: "readiness",
        workflow: "release",
        ok: true,
        base_sha: "abc",
        issues: [],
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
  it("submits standalone published operation inputs from available_contracts without scanning other workspaces", async () => {
    const call = renderItems([], true);
    fireEvent.click(await screen.findByRole("button", { name: "New work item" }));
    const dialog = within(screen.getByRole("dialog"));
    expect(dialog.queryByRole("option", { name: "manual" })).toBeNull();
    fireEvent.change(dialog.getByLabelText("Team operation"), { target: { value: "refunds" } });
    expect(dialog.queryByLabelText("Target project")).toBeNull();
    expect(dialog.getByText(/refund-id/)).toBeTruthy();
    fireEvent.change(dialog.getByLabelText("order-id"), { target: { value: "ORD-99" } });
    fireEvent.change(dialog.getByLabelText("reason"), { target: { value: "duplicate charge" } });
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
      inputs: { "order-id": "ORD-99", reason: "duplicate charge" },
      idempotency_key: expect.any(String),
    });
    expect(call).not.toHaveBeenCalledWith("run.start", expect.anything());
  });

  it("says where a request came from by the title of its bridge, or by its name", async () => {
    renderItems([
      { ...item, source: "tracker" },
      { ...item, id: "item-2", source: "pager" },
      { ...item, id: "item-3", source: "workspace" },
    ]);
    expect(await screen.findByText("via Acme Tracker")).toBeTruthy();
    expect(screen.getByText("via pager")).toBeTruthy();
    expect(screen.getByText("via Yunta")).toBeTruthy();
  });

  it.each([
    ["workspaces", "workspace"],
    ["projects", "project"],
  ])(
    "offers the %s a request can be for, and sends it again for the one chosen",
    async (kind, place) => {
      const call = renderItems(
        [],
        new YuntaRpcError({
          code: "invalid",
          rule: `${place}_required`,
          fix: `Several ${kind} fit this request. Say which one it is for.`,
          data: { [kind]: ["docs", "web"] },
        }),
      );
      fireEvent.click(await screen.findByRole("button", { name: "New work item" }));
      const dialog = within(screen.getByRole("dialog"));
      fireEvent.change(dialog.getByLabelText("Local workflow"), { target: { value: "release" } });
      fireEvent.change(dialog.getByLabelText("Request"), { target: { value: "Ship the fix" } });
      fireEvent.click(dialog.getByText("Submit request"));
      fireEvent.click(await dialog.findByRole("button", { name: "Select web" }));
      await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
      const [first, second] = call.mock.calls
        .filter(([method]) => method === "work.submit")
        .map(([, params]) => params as WorkSubmitParams);
      expect(second).toEqual({ ...first, [place]: "web", idempotency_key: expect.any(String) });
      expect(second?.idempotency_key).not.toBe(first?.idempotency_key);
    },
  );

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

  it("runs read-only diagnosis, shows reasons, and requires explicit selection and confirmation before submitting", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "shop", activeProject: "api" }),
    );
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(RUNNER_INIT);
    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "workspace.list") {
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
            },
          ],
        } as never;
      }
      if (method === "work.list") return { items: [] } as never;
      if (method === "workspace.workflows") {
        return {
          workspace: "shop",
          items: [
            {
              project: "api",
              workflow: "fix-bug",
              description: "Fix API bugs",
              access: "run",
              can_run: true,
            },
            {
              project: "manual",
              workflow: "docs",
              description: "Update docs",
              access: "read",
              can_run: false,
            },
          ],
        } as never;
      }
      if (method === "work.diagnose") {
        return {
          suggestions: [
            {
              project: "manual",
              workflow: "docs",
              reason: "Mentions documentation phrasing",
            },
            {
              project: "api",
              workflow: "fix-bug",
              reason: "Matches API checkout timeout handler",
            },
          ],
        } as never;
      }
      if (method === "work.submit") return item as never;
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

    const diagnoseBtn = await screen.findByRole<HTMLButtonElement>("button", {
      name: "Diagnose request",
    });
    await waitFor(() => expect(diagnoseBtn.disabled).toBe(false));
    fireEvent.click(diagnoseBtn);
    const dialog = within(screen.getByRole("dialog", { name: "Diagnose request (read-only)" }));
    expect(dialog.queryByRole("option", { name: "manual" })).toBeNull();
    fireEvent.change(dialog.getByLabelText("Request to diagnose"), {
      target: { value: "Fix checkout timeout in API" },
    });
    fireEvent.click(dialog.getByRole("button", { name: "Run read-only diagnosis" }));

    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("work.diagnose", {
        workspace: "shop",
        project: "api",
        request: "Fix checkout timeout in API",
      }),
    );

    expect(await dialog.findByText(/Matches API checkout timeout handler/)).toBeTruthy();
    expect(call).not.toHaveBeenCalledWith("work.submit", expect.anything());
    expect(call).not.toHaveBeenCalledWith("run.start", expect.anything());

    // Selecting read-only project cannot submit
    const [firstRadio, secondRadio] = dialog.getAllByRole("radio");
    if (!firstRadio || !secondRadio) throw new Error("Missing diagnosis suggestion radios");
    fireEvent.click(firstRadio);
    expect(dialog.getByText(/does not have run access on manual/i)).toBeTruthy();
    expect(
      dialog.getByRole<HTMLButtonElement>("button", { name: "Confirm and submit work item" })
        .disabled,
    ).toBe(true);

    // Selecting runnable project still requires explicit confirmation checkbox
    fireEvent.click(secondRadio);
    const submitBtn = dialog.getByRole<HTMLButtonElement>("button", {
      name: "Confirm and submit work item",
    });
    expect(submitBtn.disabled).toBe(true);
    fireEvent.click(dialog.getByRole("checkbox"));
    expect(submitBtn.disabled).toBe(false);
    fireEvent.click(submitBtn);

    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("work.submit", {
        workspace: "shop",
        project: "api",
        workflow: "fix-bug",
        request: "Fix checkout timeout in API",
        idempotency_key: expect.any(String),
      }),
    );
    expect(call).not.toHaveBeenCalledWith("run.start", expect.anything());
  });

  it("disables diagnosis with an explanation for a runner with only read grants, even when canRun is false", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "shop", activeProject: "manual" }),
    );
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(RUNNER_INIT);
    const readOnlyWorkspace: Workspace = {
      id: "shop",
      name: "Shop",
      projects: ["manual"],
      project_access: { manual: "read" },
      members: [{ subject: "alice", project: "manual", access: "read" }],
    };
    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "workspace.list") {
        return { can_manage: false, items: [readOnlyWorkspace] } as never;
      }
      if (method === "work.list") return { items: [] } as never;
      throw new Error(`Unexpected method ${method}`);
    });

    render(
      <QueryClientProvider
        client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
      >
        <ActiveProjectProvider>
          <WorkItems canRun={false} />
        </ActiveProjectProvider>
      </QueryClientProvider>,
    );

    const diagnoseBtn = await screen.findByRole<HTMLButtonElement>("button", {
      name: "Diagnose request",
    });
    expect(diagnoseBtn.disabled).toBe(true);
    expect(
      await screen.findByText(/Diagnosis requires run access to at least one project/i),
    ).toBeTruthy();
    expect(call).not.toHaveBeenCalledWith("work.diagnose", expect.anything());
  });

  it("prevents a runner from requesting a read-only active project via work.diagnose when another project is runnable", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "shop", activeProject: "manual" }),
    );
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(RUNNER_INIT);
    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "workspace.list") {
        return {
          can_manage: false,
          items: [
            {
              id: "shop",
              name: "Shop",
              projects: ["api", "manual"],
              project_access: { api: "run", manual: "read" },
            },
          ],
        } as never;
      }
      if (method === "work.list") return { items: [] } as never;
      if (method === "workspace.workflows") {
        return {
          workspace: "shop",
          items: [
            {
              project: "api",
              workflow: "fix-bug",
              description: "Fix API bugs",
              access: "run",
              can_run: true,
            },
            {
              project: "manual",
              workflow: "docs",
              description: "Update docs",
              access: "read",
              can_run: false,
            },
          ],
        } as never;
      }
      if (method === "work.diagnose") {
        return {
          workspace: "shop",
          mode: "deterministic",
          read_only: true,
          requires_confirmation: true,
          suggestions: [],
        } as never;
      }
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

    const diagnoseBtn = await screen.findByRole<HTMLButtonElement>("button", {
      name: "Diagnose request",
    });
    await waitFor(() => expect(diagnoseBtn.disabled).toBe(false));
    fireEvent.click(diagnoseBtn);
    const dialog = within(screen.getByRole("dialog", { name: "Diagnose request (read-only)" }));
    const projectSelect = dialog.getByLabelText<HTMLSelectElement>("Project hint (optional)");
    expect(projectSelect.value).toBe("");
    expect(Array.from(projectSelect.options, (option) => option.value)).toEqual(["", "api"]);

    fireEvent.change(dialog.getByLabelText("Request to diagnose"), {
      target: { value: "Investigate manual typo" },
    });
    fireEvent.click(dialog.getByRole("button", { name: "Run read-only diagnosis" }));

    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("work.diagnose", {
        workspace: "shop",
        request: "Investigate manual typo",
      }),
    );
  });

  it("allows a viewer with read access to diagnose read-only projects without allowing submission, even if global canRun were true", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "shop", activeProject: "manual" }),
    );
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(VIEWER_INIT);
    const readOnlyWorkspace: Workspace = {
      id: "shop",
      name: "Shop",
      projects: ["manual"],
      project_access: { manual: "read" },
      members: [{ subject: "alice", project: "manual", access: "read" }],
    };
    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "workspace.list") {
        return { can_manage: false, items: [readOnlyWorkspace] } as never;
      }
      if (method === "work.list") return { items: [] } as never;
      if (method === "workspace.workflows") {
        return {
          workspace: "shop",
          items: [
            {
              project: "manual",
              workflow: "docs",
              description: "Update docs",
              access: "read",
              can_run: false,
            },
          ],
        } as never;
      }
      if (method === "work.diagnose") {
        return {
          workspace: "shop",
          mode: "deterministic",
          read_only: true,
          requires_confirmation: true,
          suggestions: [
            {
              project: "manual",
              workflow: "docs",
              reason: "Matches docs workflow",
              score: 1,
            },
          ],
        } as never;
      }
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

    const diagnoseBtn = await screen.findByRole<HTMLButtonElement>("button", {
      name: "Diagnose request",
    });
    await waitFor(() => expect(diagnoseBtn.disabled).toBe(false));
    expect(screen.queryByRole("button", { name: "New work item" })).toBeNull();

    fireEvent.click(diagnoseBtn);
    const dialog = within(screen.getByRole("dialog", { name: "Diagnose request (read-only)" }));
    expect(dialog.getByRole("option", { name: "manual" })).toBeTruthy();
    fireEvent.change(dialog.getByLabelText("Request to diagnose"), {
      target: { value: "Update onboarding docs" },
    });
    fireEvent.click(dialog.getByRole("button", { name: "Run read-only diagnosis" }));

    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("work.diagnose", {
        workspace: "shop",
        project: "manual",
        request: "Update onboarding docs",
      }),
    );

    expect(await dialog.findByText(/Matches docs workflow/)).toBeTruthy();
    fireEvent.click(dialog.getByRole("radio"));
    expect(dialog.getByText(/does not have run access on manual/i)).toBeTruthy();
    expect(
      dialog.getByRole<HTMLButtonElement>("button", { name: "Confirm and submit work item" })
        .disabled,
    ).toBe(true);
    expect(call).not.toHaveBeenCalledWith("work.submit", expect.anything());
  });

  it("disables diagnosis with a read-access explanation for a viewer with no project grants", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "shop", activeProject: "manual" }),
    );
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(VIEWER_INIT);
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "workspace.list") {
        return {
          can_manage: false,
          items: [
            {
              id: "shop",
              name: "Shop",
              projects: ["manual"],
              project_access: {},
            },
          ],
        } as never;
      }
      if (method === "work.list") return { items: [] } as never;
      throw new Error(`Unexpected method ${method}`);
    });

    render(
      <QueryClientProvider
        client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
      >
        <ActiveProjectProvider>
          <WorkItems canRun={false} />
        </ActiveProjectProvider>
      </QueryClientProvider>,
    );

    const diagnoseBtn = await screen.findByRole<HTMLButtonElement>("button", {
      name: "Diagnose request",
    });
    expect(diagnoseBtn.disabled).toBe(true);
    expect(
      await screen.findByText(/Diagnosis requires read access to at least one project/i),
    ).toBeTruthy();
  });

  it("opens work item history drawer with revision trail, runs, deliveries, and initiative stages", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "shop", activeProject: "api" }),
    );
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(RUNNER_INIT);
    const baseItem: WorkItem = {
      ...item,
      status: "running",
      run_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
      initiative_id: "checkout-rollout",
    };

    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "workspace.list") {
        return {
          can_manage: false,
          items: [
            {
              id: "shop",
              name: "Shop",
              projects: ["api"],
              project_access: { api: "run" },
              members: [{ subject: "alice", project: "api", access: "run" }],
            },
          ],
        } as never;
      }
      if (method === "work.list") {
        const p = params as { target?: string };
        if (p.target === "item-1") {
          return {
            items: [
              {
                ...baseItem,
                history: [
                  {
                    revision: 1,
                    status: "requested",
                    kind: "submitted",
                    actor: "alice",
                    summary: "Submitted",
                  },
                  {
                    revision: 2,
                    status: "running",
                    kind: "started",
                    actor: "bob",
                    project: "api",
                    run_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                  },
                ],
                runs: [
                  {
                    run_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                    project: "api",
                    workflow: "release",
                    status: "finished",
                    stage_id: "deploy-api",
                    pr_url: "https://example.test/pr/42",
                  },
                ],
              },
            ],
          } as never;
        }
        return { items: [baseItem] } as never;
      }
      if (method === "initiative.get") {
        return {
          id: "checkout-rollout",
          description: "Rollout",
          state: "running",
          updated_at_ms: Date.now(),
          stages: [
            {
              id: "deploy-api",
              project_id: "api",
              workflow: "release",
              status: "succeeded",
              run_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
              pr_url: "https://example.test/pr/42",
            },
          ],
        } as never;
      }
      throw new Error(`Unexpected method ${method}`);
    });

    const rootRoute = createRootRoute({
      component: () => <WorkItems canRun />,
    });
    const runRoute = createRoute({
      getParentRoute: () => rootRoute,
      path: "/runs/$runId",
      component: () => <div>Run</div>,
    });
    const workRoute = createRoute({
      getParentRoute: () => rootRoute,
      path: "/work",
      component: () => <div>Work</div>,
    });
    const router = createRouter({
      routeTree: rootRoute.addChildren([runRoute, workRoute]),
      history: createMemoryHistory({ initialEntries: ["/"] }),
    });

    render(
      <QueryClientProvider
        client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
      >
        <ActiveProjectProvider>
          <RouterProvider router={router} />
        </ActiveProjectProvider>
      </QueryClientProvider>,
    );

    fireEvent.click(await screen.findByRole("button", { name: "History for item-1" }));
    await waitFor(() => expect(call).toHaveBeenCalledWith("work.list", { target: "item-1" }));

    const drawer = within(await screen.findByRole("dialog", { name: "Work item item-1" }));
    expect(await drawer.findByText("r1")).toBeTruthy();
    expect(drawer.getByText("Submitted")).toBeTruthy();
    expect(drawer.getByText("stage deploy-api")).toBeTruthy();
    expect(drawer.getByText("No verification result")).toBeTruthy();
    expect(drawer.queryByText("Verified")).toBeNull();
    expect(drawer.getByRole("link", { name: "Open run →" })).toBeTruthy();
    expect(drawer.getByRole("link", { name: "Receipt →" })).toBeTruthy();
    expect(drawer.getByRole("link", { name: "Open initiative →" })).toBeTruthy();
  });

  it("connects an existing work item to a defined initiative via initiative.start {id, workspace, work_item} and refreshes work.list {target} history", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "shop", activeProject: "api" }),
    );
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(RUNNER_INIT);
    let linked = false;
    const standaloneItem: WorkItem = {
      ...item,
      id: "wi-continue",
      status: "ready",
      request: "Coordinate checkout migration",
    };

    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "workspace.list") {
        return {
          can_manage: false,
          items: [
            {
              id: "shop",
              name: "Shop",
              projects: ["api"],
              project_access: { api: "run" },
            },
          ],
        } as never;
      }
      if (method === "work.list") {
        const p = params as { target?: string };
        const current: WorkItem = linked
          ? {
              ...standaloneItem,
              status: "running",
              initiative_id: "checkout-rollout",
              history: [
                { revision: 1, status: "ready", kind: "submitted", actor: "alice" },
                {
                  revision: 2,
                  status: "running",
                  kind: "initiative_started",
                  actor: "alice",
                  initiative_id: "checkout-rollout",
                  summary: "Continued work item into initiative `checkout-rollout`.",
                },
              ],
            }
          : {
              ...standaloneItem,
              history: [{ revision: 1, status: "ready", kind: "submitted", actor: "alice" }],
            };
        if (p.target === "wi-continue") {
          return { items: [current] } as never;
        }
        return { items: [current] } as never;
      }
      if (method === "initiative.list") {
        return {
          initiatives: [
            {
              id: "checkout-rollout",
              description: "Migrate checkout",
              state: linked ? "running" : "defined",
              updated_at_ms: Date.now(),
              stages: [],
            },
          ],
        } as never;
      }
      if (method === "initiative.start") {
        linked = true;
        return {
          id: "checkout-rollout",
          description: "Migrate checkout",
          state: "running",
          updated_at_ms: Date.now(),
          stages: [],
        } as never;
      }
      if (method === "initiative.get") {
        return {
          id: "checkout-rollout",
          description: "Migrate checkout",
          state: "running",
          updated_at_ms: Date.now(),
          stages: [],
        } as never;
      }
      throw new Error(`Unexpected method ${method}`);
    });

    const rootRoute = createRootRoute({ component: () => <WorkItems canRun /> });
    const runRoute = createRoute({
      getParentRoute: () => rootRoute,
      path: "/runs/$runId",
      component: () => <div>Run</div>,
    });
    const workRoute = createRoute({
      getParentRoute: () => rootRoute,
      path: "/work",
      component: () => <div>Work</div>,
    });
    const router = createRouter({
      routeTree: rootRoute.addChildren([runRoute, workRoute]),
      history: createMemoryHistory({ initialEntries: ["/"] }),
    });

    render(
      <QueryClientProvider
        client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
      >
        <ActiveProjectProvider>
          <RouterProvider router={router} />
        </ActiveProjectProvider>
      </QueryClientProvider>,
    );

    fireEvent.click(await screen.findByRole("button", { name: "History for wi-continue" }));
    const drawer = within(await screen.findByRole("dialog", { name: "Work item wi-continue" }));

    fireEvent.click(drawer.getByRole("button", { name: "Connect initiative…" }));
    fireEvent.click(await drawer.findByRole("button", { name: "Start initiative" }));

    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("initiative.start", {
        id: "checkout-rollout",
        workspace: "shop",
        work_item: "wi-continue",
      }),
    );

    // Drawer refreshes `work.list { target: "wi-continue" }` and shows continuity into the initiative
    expect(
      await drawer.findByText(/Continued work item into initiative `checkout-rollout`/),
    ).toBeTruthy();
    expect(drawer.getByRole("link", { name: "Open initiative →" })).toBeTruthy();
  });

  it("shows server operation_inputs read-only in the review dialog before Accept and run without sending inputs back", async () => {
    const longToken = `${"k=v;".repeat(32)}end`;
    const requestedOp: WorkItem = {
      ...item,
      id: "item-op-1",
      status: "requested",
      operation: "refunds",
      can_respond: true,
      operation_inputs: {
        "order-id": 'ORD-99="quoted"',
        reason: "safe\r\u001b[31mred\u001b[0m\u202eevil",
        payload: longToken,
      },
    };
    const call = renderItems([requestedOp]);

    fireEvent.click(await screen.findByRole("button", { name: "Review request" }));
    const dialog = within(screen.getByRole("dialog", { name: "Review team request" }));
    const inputsRegion = dialog.getByRole("region", { name: "Submitted operation inputs" });

    expect(within(inputsRegion).queryAllByRole("textbox")).toHaveLength(0);
    expect(within(inputsRegion).getByText('ORD-99="quoted"')).toBeTruthy();
    expect(within(inputsRegion).getByText(longToken)).toBeTruthy();
    expect(
      within(inputsRegion).getByText("safe\\r\\u001b[31mred\\u001b[0m\\u202eevil"),
    ).toBeTruthy();
    expect(
      within(inputsRegion).getByText("Control characters are shown as escape sequences."),
    ).toBeTruthy();

    expect(await dialog.findByText("shop/api")).toBeTruthy();
    expect(call).not.toHaveBeenCalledWith("work.respond", expect.anything());

    fireEvent.click(dialog.getByRole("button", { name: "Accept and run" }));
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("work.respond", { id: "item-op-1", action: "accept" }),
    );
  });

  it("shows server operation_inputs in detail drawer and clears stale values on item switch or permission loss", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "shop", activeProject: "api" }),
    );
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(RUNNER_INIT);

    let revokeDetailAccess = false;
    const opItem: WorkItem = {
      ...item,
      id: "item-op-a",
      status: "requested",
      operation: "refunds",
      can_respond: true,
      operation_inputs: {
        "order-id": "ORD-77",
        filter: "kind='card' & mode=fast",
      },
    };
    const plainItem: WorkItem = {
      ...item,
      id: "item-op-b",
      status: "ready",
      request: "Plain work item",
      can_respond: true,
    };

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "workspace.list") {
        return {
          can_manage: false,
          items: [
            {
              id: "shop",
              name: "Shop",
              projects: ["api"],
              project_access: { api: "run" },
            },
          ],
        } as never;
      }
      if (method === "work.list") {
        const p = params as { target?: string };
        if (p.target === "item-op-a") {
          return { items: revokeDetailAccess ? [] : [opItem] } as never;
        }
        if (p.target === "item-op-b") {
          return { items: [plainItem] } as never;
        }
        return { items: [opItem, plainItem] } as never;
      }
      throw new Error(`Unexpected method ${method}`);
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(
      <QueryClientProvider client={qc}>
        <ActiveProjectProvider>
          <WorkItems canRun />
        </ActiveProjectProvider>
      </QueryClientProvider>,
    );

    fireEvent.click(await screen.findByRole("button", { name: "History for item-op-a" }));
    const drawerA = within(await screen.findByRole("dialog", { name: "Work item item-op-a" }));
    const regionA = drawerA.getByRole("region", { name: "Submitted operation inputs" });
    expect(within(regionA).getByText("ORD-77")).toBeTruthy();
    expect(within(regionA).getByText("kind='card' & mode=fast")).toBeTruthy();

    fireEvent.click(drawerA.getByRole("button", { name: "Close drawer" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    fireEvent.click(screen.getByRole("button", { name: "History for item-op-b" }));
    const drawerB = within(await screen.findByRole("dialog", { name: "Work item item-op-b" }));
    expect(drawerB.queryByRole("region", { name: "Submitted operation inputs" })).toBeNull();
    expect(drawerB.queryByText("ORD-77")).toBeNull();

    fireEvent.click(drawerB.getByRole("button", { name: "Close drawer" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    revokeDetailAccess = true;
    fireEvent.click(screen.getByRole("button", { name: "History for item-op-a" }));
    const drawerRevoked = within(
      await screen.findByRole("dialog", { name: "Work item item-op-a" }),
    );
    await waitFor(() =>
      expect(
        drawerRevoked.queryByRole("region", { name: "Submitted operation inputs" }),
      ).toBeNull(),
    );
    expect(drawerRevoked.queryByText("ORD-77")).toBeNull();
  });

  it("closes the review dialog and drops stale inputs if can_respond permissions are revoked", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "shop", activeProject: "api" }),
    );
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(RUNNER_INIT);

    let allowRespond = true;
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "workspace.list") {
        return {
          can_manage: false,
          items: [
            {
              id: "shop",
              name: "Shop",
              projects: ["api"],
              project_access: { api: "run" },
            },
          ],
        } as never;
      }
      if (method === "work.list") {
        const liveItem: WorkItem = allowRespond
          ? {
              ...item,
              id: "item-perm",
              status: "requested",
              operation: "refunds",
              can_respond: true,
              operation_inputs: { "order-id": "ORD-SECRET" },
            }
          : {
              ...item,
              id: "item-perm",
              status: "requested",
              operation: "refunds",
              can_respond: false,
            };
        return { items: [liveItem] } as never;
      }
      if (method === "run.preflight") {
        return {
          mode: "readiness",
          workflow: "release",
          ok: true,
          base_sha: "abc",
          issues: [],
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
      }
      throw new Error(`Unexpected method ${method}`);
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(
      <QueryClientProvider client={qc}>
        <ActiveProjectProvider>
          <WorkItems canRun />
        </ActiveProjectProvider>
      </QueryClientProvider>,
    );

    fireEvent.click(await screen.findByRole("button", { name: "Review request" }));
    const dialog = within(screen.getByRole("dialog", { name: "Review team request" }));
    expect(dialog.getByText("ORD-SECRET")).toBeTruthy();

    allowRespond = false;
    await qc.invalidateQueries({ queryKey: ["workItems"] });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(screen.queryByText("ORD-SECRET")).toBeNull();
  });
});
