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
import type { DaemonStatusView, InitializeResult } from "../../protocol/generated";
import { InitiativesTab } from "./InitiativesTab";

afterEach(() => {
  cleanup();
  window.localStorage.clear();
  vi.restoreAllMocks();
});

const READY_STATUS: DaemonStatusView = {
  version: "0.1.0",
  uptime_secs: 10,
  sandbox_backend: "seatbelt",
  live_runs: 0,
  waiting_runs: 0,
  socket_path: "/tmp/yunta.sock",
};

const RUNNER_INIT: InitializeResult = {
  protocol_version: 1,
  server_version: "0.1.0",
  capabilities: ["web"],
  role: "runner",
  actor_id: "alice",
};

function renderInitiatives() {
  const rootRoute = createRootRoute({
    component: () => <InitiativesTab />,
  });
  const runsRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/runs/$runId",
    component: () => <div>Run detail</div>,
  });
  const workRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/work",
    component: () => <div>Work</div>,
  });
  const router = createRouter({
    routeTree: rootRoute.addChildren([runsRoute, workRoute]),
    history: createMemoryHistory({ initialEntries: ["/"] }),
  });

  return render(
    <QueryClientProvider
      client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
    >
      <ActiveProjectProvider>
        <RouterProvider router={router} />
      </ActiveProjectProvider>
    </QueryClientProvider>,
  );
}

describe("InitiativesTab", () => {
  it("uses available_contracts on the active workspace alone, enforces public-only operation placeholders, and defines an initiative", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "shop", activeProject: "storefront" }),
    );
    let initiatives = [
      {
        id: "existing-rollout",
        description: "Existing rollout with operation output",
        state: "completed",
        updated_at_ms: Date.now() - 60_000,
        stages: [
          {
            id: "refund-op",
            project_id: "storefront",
            workflow: "",
            operation: "refunds",
            status: "succeeded",
            outputs: { "refund-id": "rf_987", status: "approved" },
          },
        ],
      },
    ];

    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(RUNNER_INIT);
    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "initiative.list") return { initiatives } as never;
      if (method === "workspace.list") {
        return {
          can_manage: false,
          items: [
            {
              id: "shop",
              name: "Shop",
              projects: ["storefront", "docs"],
              project_access: { storefront: "run", docs: "read" },
              available_contracts: [
                { name: "refunds", inputs: ["order-id"], outputs: ["refund-id"] },
              ],
              available_operations: ["refunds"],
              members: [{ subject: "alice", project: "storefront", access: "run" }],
            },
            {
              id: "payments",
              name: "Payments",
              projects: ["ledger"],
              operations: [
                {
                  name: "secret-other-op",
                  project: "ledger",
                  workflow: "private-wf",
                  consumers: ["other"],
                  inputs: ["secret-in"],
                  outputs: ["secret-out"],
                },
              ],
            },
          ],
        } as never;
      }
      if (method === "workspace.workflows") {
        return {
          workspace: "shop",
          items: [
            {
              project: "storefront",
              workflow: "update-order",
              description: "Update order",
              access: "run",
              can_run: true,
            },
            {
              project: "docs",
              workflow: "docs-sync",
              description: "Read-only docs",
              access: "read",
              can_run: false,
            },
          ],
        } as never;
      }
      if (method === "initiative.check") return { ok: true, errors: [] } as never;
      if (method === "initiative.define") {
        const spec = (params as { spec: { id: string; description?: string } }).spec;
        initiatives = [
          ...initiatives,
          {
            id: spec.id,
            description: spec.description ?? "",
            state: "defined",
            updated_at_ms: Date.now(),
            stages: [],
          },
        ];
        return initiatives.at(-1) as never;
      }
      throw new Error(`Unexpected method ${method}`);
    });

    renderInitiatives();

    // Displays operation stage and runtime output values in existing initiative
    expect(await screen.findByText("operation refunds")).toBeTruthy();
    expect(screen.getByText("rf_987")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "New initiative" }));
    const dialog = within(await screen.findByRole("dialog", { name: "New initiative" }));
    fireEvent.change(dialog.getByLabelText("Initiative ID"), {
      target: { value: "refund-flow" },
    });

    // Stage 1: operation stage (consumer project = storefront; read-only `docs` is excluded)
    const stage1Fieldset = dialog.getAllByRole("group")[0];
    if (!stage1Fieldset) throw new Error("Missing stage 1 fieldset");
    const s1 = within(stage1Fieldset);
    expect(s1.queryByRole("option", { name: "docs" })).toBeNull();
    fireEvent.change(s1.getByLabelText("Stage ID"), { target: { value: "call-refund" } });
    fireEvent.change(s1.getByLabelText("Stage 1 kind"), { target: { value: "operation" } });
    fireEvent.change(s1.getByLabelText("Consumer project"), { target: { value: "storefront" } });
    fireEvent.change(s1.getByLabelText("Operation"), { target: { value: "refunds" } });
    fireEvent.click(await s1.findByRole("button", { name: "+ order-id" }));
    fireEvent.change(s1.getByLabelText("Stage call-refund input value 1"), {
      target: { value: "ORD-42" },
    });

    // Stage 2: downstream workflow stage — first verify private git field on operation stage is rejected
    fireEvent.click(dialog.getByRole("button", { name: "Add workflow stage" }));
    const stage2Fieldset = dialog.getAllByRole("group")[1];
    if (!stage2Fieldset) throw new Error("Missing stage 2 fieldset");
    const s2 = within(stage2Fieldset);
    fireEvent.change(s2.getByLabelText("Stage ID"), { target: { value: "sync-storefront" } });
    fireEvent.change(s2.getByLabelText("Project"), { target: { value: "storefront" } });
    fireEvent.change(s2.getByLabelText("Workflow"), { target: { value: "update-order" } });

    const refundOutputToken = `${"$"}{stages.call-refund.outputs.refund-id}`;
    fireEvent.click(await s2.findByRole("button", { name: refundOutputToken }));

    // Trying to reference a private git field blocks submission before calling RPC
    fireEvent.change(s2.getByLabelText("Stage sync-storefront input value 1"), {
      target: { value: `${"$"}{stages.call-refund.merge_sha}` },
    });
    expect(await dialog.findByText(/cannot reference private field "merge_sha"/i)).toBeTruthy();
    expect(
      dialog.getByRole<HTMLButtonElement>("button", { name: "Create initiative" }).disabled,
    ).toBe(true);

    // Restoring valid public declared output re-enables Check & Create
    fireEvent.change(s2.getByLabelText("Stage sync-storefront input value 1"), {
      target: { value: refundOutputToken },
    });

    fireEvent.click(dialog.getByRole("button", { name: "Check plan" }));
    expect(await dialog.findByText("Initiative plan is valid.")).toBeTruthy();

    fireEvent.click(dialog.getByRole("button", { name: "Create initiative" }));
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("initiative.define", {
        spec: {
          id: "refund-flow",
          stages: [
            {
              id: "call-refund",
              project_id: "storefront",
              operation: "refunds",
              inputs: { "order-id": "ORD-42" },
            },
            {
              id: "sync-storefront",
              project_id: "storefront",
              workflow: "update-order",
              wait_for: "merged",
              on_upstream_no_changes: "skip",
              after: ["call-refund"],
              inputs: { "refund-id": refundOutputToken },
            },
          ],
        },
      }),
    );
  });

  it("connects an existing work item when starting a defined initiative via From request", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "shop", activeProject: "storefront" }),
    );
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(RUNNER_INIT);
    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workspace.list") {
        return {
          can_manage: false,
          items: [
            {
              id: "shop",
              name: "Shop",
              projects: ["storefront"],
              project_access: { storefront: "run" },
            },
          ],
        } as never;
      }
      if (method === "initiative.list") {
        return {
          initiatives: [
            {
              id: "checkout-plan",
              description: "Checkout rollout",
              state: "defined",
              updated_at_ms: Date.now(),
              stages: [],
            },
          ],
        } as never;
      }
      if (method === "work.list") {
        return {
          items: [
            {
              id: "wi-42",
              workspace: "shop",
              project: "storefront",
              workflow: "ship",
              request: "Upgrade checkout API",
              choices: [],
              actor: "alice",
              status: "ready",
              can_respond: true,
            },
          ],
        } as never;
      }
      if (method === "initiative.start") {
        return {
          id: "checkout-plan",
          description: "Checkout rollout",
          state: "running",
          updated_at_ms: Date.now(),
          stages: [],
        } as never;
      }
      throw new Error(`Unexpected method ${method}`);
    });

    renderInitiatives();

    fireEvent.click(await screen.findByRole("button", { name: "From request…" }));
    const dialog = within(
      await screen.findByRole("dialog", { name: "Start checkout-plan from request" }),
    );
    await dialog.findByLabelText("Work item to continue");
    fireEvent.click(dialog.getByRole("button", { name: "Start with request" }));

    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("initiative.start", {
        id: "checkout-plan",
        workspace: "shop",
        work_item: "wi-42",
      }),
    );
  });

  it("offers the workspaces an initiative can start in when nobody said which one", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(RUNNER_INIT);
    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workspace.list") return { can_manage: false, items: [] } as never;
      if (method === "initiative.list") {
        const rollout = { id: "rollout", state: "defined", updated_at_ms: 0, stages: [] };
        return { initiatives: [rollout] } as never;
      }
      if (method === "initiative.start") {
        if ((params as { workspace?: string }).workspace) return { id: "rollout" } as never;
        throw new YuntaRpcError({
          code: "invalid",
          rule: "workspace_required",
          problem: "Several workspaces fit this request.",
          fix: "Say which one it is for.",
          data: { workspaces: ["payments", "shop"] },
        });
      }
      throw new Error(`Unexpected method ${method}`);
    });
    renderInitiatives();
    fireEvent.click(await screen.findByRole("button", { name: "Start" }));
    fireEvent.click(await screen.findByRole("button", { name: "Select shop" }));
    await waitFor(() => expect(screen.queryByRole("button", { name: "Select shop" })).toBeNull());
    expect(
      call.mock.calls
        .filter(([method]) => method === "initiative.start")
        .map(([, params]) => params),
    ).toEqual([{ id: "rollout" }, { id: "rollout", workspace: "shop" }]);
  });

  it("hides mutation buttons when the active workspace has empty project_access (no scope widening)", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "shop", activeProject: "storefront" }),
    );
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(RUNNER_INIT);
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workspace.list") {
        return {
          can_manage: true,
          items: [
            {
              id: "shop",
              name: "Shop",
              projects: ["storefront"],
              can_manage: true,
              can_configure: false,
              project_access: {},
              members: [{ subject: "bob", project: "storefront", access: "approve" }],
            },
          ],
        } as never;
      }
      if (method === "initiative.list") {
        return {
          initiatives: [
            {
              id: "checkout-plan",
              description: "Checkout rollout",
              state: "defined",
              updated_at_ms: Date.now(),
              stages: [],
            },
          ],
        } as never;
      }
      throw new Error(`Unexpected method ${method}`);
    });

    renderInitiatives();

    expect(await screen.findByText("checkout-plan")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "New initiative" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
    expect(screen.queryByRole("button", { name: "From request…" })).toBeNull();
  });
});
