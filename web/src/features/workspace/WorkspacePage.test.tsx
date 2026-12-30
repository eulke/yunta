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
import { ActiveProjectProvider, useActiveProject } from "../../lib/project";
import { yuntaClient } from "../../protocol/client";
import type {
  DaemonStatusView,
  InitializeResult,
  KnownBridge,
  Workspace,
} from "../../protocol/generated";
import { WorkspacePage, type WorkspaceSearchParams, type WorkspaceTab } from "./WorkspacePage";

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

const OWNER_INIT: InitializeResult = {
  protocol_version: 1,
  server_version: "0.1.0",
  capabilities: ["web"],
  role: "runner",
  actor_id: "carol",
};

function renderWorkspaceHub(initialPath = "/workspace") {
  const rootRoute = createRootRoute();
  const workspaceRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/workspace",
    validateSearch: (search: Record<string, unknown>): WorkspaceSearchParams => ({
      ...(typeof search.tab === "string" ? { tab: search.tab as WorkspaceTab } : {}),
    }),
    component: function View() {
      const search = workspaceRoute.useSearch();
      const { setActiveProject } = useActiveProject();
      return (
        <div>
          <button type="button" onClick={() => setActiveProject("storefront", "shop")}>
            Switch to shop
          </button>
          <WorkspacePage search={search} />
        </div>
      );
    },
  });
  const stubPaths = ["/work", "/knowledge", "/inbox", "/settings/$scope", "/editor/$workflow"];
  const stubs = stubPaths.map((path) =>
    createRoute({
      getParentRoute: () => rootRoute,
      path,
      component: () => <div>{path}</div>,
    }),
  );
  const router = createRouter({
    routeTree: rootRoute.addChildren([workspaceRoute, ...stubs]),
    history: createMemoryHistory({ initialEntries: [initialPath] }),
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

const TRACKER: KnownBridge = {
  name: "tracker",
  title: "Acme Tracker",
  version: "2.0.0",
  facts: { board: { title: "Board", example: "PAY" } },
};

describe("WorkspacePage", () => {
  it("lets administrators create the first organization from Workspaces", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue({ ...OWNER_INIT, role: "admin" });
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "organization.list")
        return { can_create: true, can_manage: true, items: [] } as never;
      return { can_manage: true, items: [] } as never;
    });
    renderWorkspaceHub();
    const link = await screen.findByRole("link", { name: "Create organization" });
    expect(link.getAttribute("href")).toBe("/settings/organization");
    expect(screen.queryByRole("link", { name: "Organizations & teams" })).toBeNull();
  });
  it("renders server-projected access, available_contracts, and rules for configurators while respecting explicit false on other workspaces", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "payments", activeProject: "api" }),
    );
    let paymentsWorkspace: Workspace = {
      id: "payments",
      name: "Payments",
      revision: 4,
      organization: "acme",
      administrators: ["carol"],
      can_manage: true,
      can_configure: true,
      project_access: { api: "run", ledger: "read" },
      projects: ["api", "ledger"],
      knowledge: ["runbook"],
      members: [
        { subject: "team:core", project: "api", access: "run" },
        { subject: "group:finance", project: "ledger", access: "read" },
        { subject: "bridge:tracker", project: "ledger", access: "read" },
      ],
      operations: [
        {
          name: "refunds",
          project: "api",
          workflow: "approve-refund",
          consumers: ["shop"],
          inputs: ["order-id"],
          outputs: ["refund-id"],
        },
      ],
      available_contracts: [{ name: "notify", inputs: ["channel-id"], outputs: ["message-ts"] }],
      available_operations: ["notify"],
      automations: [
        {
          id: "triage-bugs",
          source: "chat",
          pattern: "checkout",
          project: "api",
          workflow: "triage",
          enabled: true,
          conditions: { labels: ["bug"], facts: { room: "C1" } },
        },
      ],
    };

    const shopWorkspace: Workspace = {
      id: "shop",
      name: "Shop",
      revision: 1,
      can_manage: false,
      can_configure: false,
      project_access: { storefront: "read" },
      projects: ["storefront"],
      members: [{ subject: "carol", project: "storefront", access: "read" }],
      automations: [],
    };

    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(OWNER_INIT);
    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "bridge.list") return { items: [TRACKER] } as never;
      if (method === "workspace.list") {
        // Global catalog can_manage=true (org owner), but `shop` has explicit false!
        return { can_manage: true, items: [paymentsWorkspace, shopWorkspace] } as never;
      }
      if (method === "organization.list") {
        return {
          can_manage: true,
          can_create: false,
          managed_ids: ["acme"],
          items: [
            {
              id: "acme",
              name: "Acme Platform",
              revision: 1,
              owners: ["carol"],
              projects: ["api", "ledger"],
            },
          ],
        } as never;
      }
      if (method === "team.list") {
        return {
          can_manage: true,
          items: [
            {
              id: "core",
              name: "Payments Core",
              revision: 2,
              organization: "acme",
              members: ["carol", "bob"],
              projects: ["api"],
            },
          ],
        } as never;
      }
      if (method === "workspace.workflows") {
        const ws = (params as { workspace: string }).workspace;
        if (ws === "payments") {
          return {
            workspace: "payments",
            items: [
              {
                project: "api",
                workflow: "triage",
                description: "Triage incoming bugs",
                access: "run",
                can_run: true,
              },
              {
                project: "ledger",
                workflow: "audit",
                description: "Audit ledger",
                access: "read",
                can_run: false,
              },
            ],
          } as never;
        }
        return {
          workspace: "shop",
          items: [
            {
              project: "storefront",
              workflow: "build-ui",
              description: "Build UI",
              access: "read",
              can_run: false,
            },
          ],
        } as never;
      }
      if (method === "workspace.save") {
        const next = (params as { workspace: Workspace }).workspace;
        paymentsWorkspace = {
          ...paymentsWorkspace,
          ...next,
          revision: (next.revision ?? 0) + 1,
        };
        return paymentsWorkspace as never;
      }
      throw new Error(`Unexpected method ${method}`);
    });

    renderWorkspaceHub("/workspace");

    expect(await screen.findByRole("heading", { name: "Payments" })).toBeTruthy();
    expect(screen.getByText("Acme Platform (acme)")).toBeTruthy();

    // Projects tab shows owning team, projected access (`run` & `read`), and workflow `can_run` badges
    fireEvent.click(screen.getByRole("tab", { name: "Projects" }));
    expect(await screen.findByText("Payments Core (team:core)")).toBeTruthy();
    expect(screen.getByText("My access: run")).toBeTruthy();
    expect(screen.getByText("My access: read")).toBeTruthy();
    expect(screen.getByText("triage")).toBeTruthy();
    expect(screen.getByText("Read-only")).toBeTruthy();

    // Members tab says what each subject with a grant is
    fireEvent.click(screen.getByRole("tab", { name: "Members" }));
    expect(await screen.findByText("team:core")).toBeTruthy();
    const pillOf = (subject: string) => screen.getByText(subject).nextElementSibling?.textContent;
    expect(["team:core", "group:finance", "bridge:tracker"].map(pillOf)).toEqual([
      "Team",
      "Group",
      "Bridge",
    ]);
    expect(screen.getByText("Payments Core · 2 members")).toBeTruthy();

    // Operations tab shows published operation contracts and consumer `available_contracts`
    fireEvent.click(screen.getByRole("tab", { name: "Operations" }));
    expect(await screen.findByText("refunds")).toBeTruthy();
    expect(screen.getByText("order-id")).toBeTruthy();
    expect(screen.getByText("refund-id")).toBeTruthy();
    expect(screen.getByText("notify")).toBeTruthy();
    expect(screen.getByText("channel-id")).toBeTruthy();
    expect(screen.getByText("message-ts")).toBeTruthy();

    // Adding a rule for a bridge the server describes keeps the one of a bridge it knows nothing of.
    fireEvent.click(screen.getByRole("tab", { name: "Automations" }));
    expect(await screen.findByText("triage-bugs")).toBeTruthy();
    expect(screen.getByText("room: C1")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Add automation" }));
    const autoDialog = within(screen.getByRole("dialog", { name: "New automation" }));
    fireEvent.change(autoDialog.getByLabelText("Automation ID"), {
      target: { value: "pay-board" },
    });
    fireEvent.change(autoDialog.getByLabelText("Where it comes from"), {
      target: { value: "tracker" },
    });
    fireEvent.change(autoDialog.getByLabelText("Text"), { target: { value: "*" } });
    fireEvent.change(autoDialog.getByLabelText("Project (optional)"), {
      target: { value: "api" },
    });
    fireEvent.change(autoDialog.getByLabelText("Workflow (optional)"), {
      target: { value: "triage" },
    });
    fireEvent.click(autoDialog.getByRole("button", { name: "Add Board" }));
    fireEvent.change(autoDialog.getByLabelText("Board"), { target: { value: "PAY" } });
    fireEvent.click(autoDialog.getByRole("button", { name: "Create automation" }));

    await waitFor(() => {
      const saveCalls = call.mock.calls.filter(([m]) => m === "workspace.save");
      expect(saveCalls).toHaveLength(1);
      const savedPayload = (saveCalls[0]?.[1] as { workspace: Record<string, unknown> } | undefined)
        ?.workspace;
      expect(savedPayload?.revision).toBe(4);
      expect(savedPayload?.can_manage).toBeUndefined();
      expect(savedPayload?.available_operations).toBeUndefined();
      expect(savedPayload?.automations).toEqual([
        {
          id: "triage-bugs",
          source: "chat",
          pattern: "checkout",
          project: "api",
          workflow: "triage",
          enabled: true,
          conditions: { labels: ["bug"], facts: { room: "C1" } },
        },
        {
          id: "pay-board",
          source: "tracker",
          pattern: "*",
          project: "api",
          workflow: "triage",
          enabled: true,
          conditions: { facts: { board: "PAY" } },
        },
      ]);
    });

    // Switching to `shop` where explicit can_manage=false & can_configure=false overrides catalog can_manage=true
    fireEvent.click(screen.getByRole("button", { name: "Switch to shop" }));
    expect(await screen.findByRole("heading", { name: "Shop" })).toBeTruthy();
    expect(screen.queryByText("triage-bugs")).toBeNull();
    expect(screen.queryByRole("button", { name: "Add automation" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Edit workspace" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Manage members & defaults" })).toBeNull();
    fireEvent.click(screen.getByRole("tab", { name: "Projects" }));
    fireEvent.click(await screen.findByRole("button", { name: "Project settings for storefront" }));
    await screen.findByText("/settings/$scope");
    expect(
      JSON.parse(window.localStorage.getItem("yunta.web.workspaceProject") ?? "{}"),
    ).toMatchObject({
      activeWorkspace: "shop",
      activeProject: "storefront",
    });
  });

  it("gives a delegated administrator the defaults and no configuration, and shows No grant when project_access is empty", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "payments", activeProject: "api" }),
    );
    const delegatedWs: Workspace = {
      id: "payments",
      name: "Payments",
      revision: 2,
      organization: "acme",
      administrators: ["carol"],
      can_manage: true,
      can_configure: false,
      project_access: {},
      projects: ["api"],
      members: [{ subject: "bob", project: "api", access: "approve" }],
      automations: [
        {
          id: "from-chat",
          source: "chat",
          pattern: "*",
          project: "api",
          enabled: true,
        },
      ],
    };

    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(OWNER_INIT);
    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workspace.list") return { can_manage: false, items: [delegatedWs] } as never;
      if (method === "organization.list") return { can_manage: false, items: [] } as never;
      if (method === "team.list") return { can_manage: false, items: [] } as never;
      if (method === "workspace.workflows") return { workspace: "payments", items: [] } as never;
      if (method === "workspace.save") return delegatedWs as never;
      throw new Error(`Unexpected method ${method}`);
    });

    renderWorkspaceHub("/workspace");

    expect(await screen.findByRole("heading", { name: "Payments" })).toBeTruthy();
    expect(screen.getByText("Delegated admin")).toBeTruthy();
    expect(screen.getByText("My access: No grant")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Project settings for api" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Edit workspace" })).toBeNull();
    expect(screen.getByRole("button", { name: "Manage members & defaults" })).toBeTruthy();

    fireEvent.click(screen.getByRole("tab", { name: "Automations" }));
    expect(await screen.findByText("from-chat")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Add automation" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Add default" }));
    const dialog = within(screen.getByRole("dialog", { name: "New default" }));
    expect(dialog.queryByLabelText("Workflow (optional)")).toBeNull();
    fireEvent.change(dialog.getByLabelText("Automation ID"), { target: { value: "the-rest" } });
    fireEvent.change(dialog.getByLabelText("Text"), { target: { value: "*" } });
    fireEvent.change(dialog.getByLabelText("Project (optional)"), { target: { value: "" } });
    fireEvent.click(dialog.getByRole("button", { name: "Create default" }));
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("workspace.save", {
        workspace: expect.objectContaining({
          automations: [
            ...(delegatedWs.automations ?? []),
            { id: "the-rest", pattern: "*", enabled: true },
          ],
        }),
      }),
    );
  });
});
