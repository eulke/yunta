// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  Outlet,
  RouterProvider,
} from "@tanstack/react-router";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { InboxPage } from "../features/inbox/InboxPage";
import { KnowledgePage } from "../features/knowledge/KnowledgePage";
import { RunWindowPage } from "../features/runs/RunWindowPage";
import { InitiativesTab } from "../features/work/InitiativesTab";
import { MergeQueueTab } from "../features/work/MergeQueueTab";
import { ActiveProjectProvider, useProjectSwitchGuard } from "../lib/project";
import { ThemeProvider } from "../lib/theme";
import { YuntaRpcError, yuntaClient } from "../protocol/client";
import type { DaemonStatusView, InitializeResult } from "../protocol/generated";
import { PROTOCOL_VERSION } from "../protocol/generated";
import { RealtimeProvider } from "../protocol/queries";
import { AppShell } from "./AppShell";
import { useProjectChoices } from "./projectChoices";

class IdleMockWebSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  readyState = IdleMockWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  onclose: ((ev: { code: number }) => void) | null = null;
  send(): void {}
  close(): void {
    this.readyState = IdleMockWebSocket.CLOSED;
  }
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  window.localStorage.clear();
});

function ProjectTrigger({ guarded }: { guarded: boolean }) {
  useProjectSwitchGuard(guarded, "Switching discards your draft.");
  const { label, openPicker } = useProjectChoices();
  return (
    <button type="button" onClick={openPicker}>
      Page project, {label}
    </button>
  );
}

function renderAppShell(queryClient: QueryClient, page: "inbox" | "guarded" | "plain" = "plain") {
  (globalThis as unknown as { WebSocket: typeof IdleMockWebSocket }).WebSocket = IdleMockWebSocket;

  const rootRoute = createRootRoute({
    component: () => (
      <AppShell>
        <Outlet />
      </AppShell>
    ),
  });
  const inboxRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/inbox",
    component: () =>
      page === "inbox" ? (
        <InboxPage />
      ) : (
        <div>
          <p>Inbox workspace body</p>
          <ProjectTrigger guarded={page === "guarded"} />
        </div>
      ),
  });
  const daemonRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/daemon",
    component: () => <div>Daemon view</div>,
  });
  const router = createRouter({
    routeTree: rootRoute.addChildren([inboxRoute, daemonRoute]),
    history: createMemoryHistory({ initialEntries: ["/inbox"] }),
  });

  return render(
    <ThemeProvider>
      <ActiveProjectProvider>
        <QueryClientProvider client={queryClient}>
          <RealtimeProvider wsFactory={() => new IdleMockWebSocket() as unknown as WebSocket}>
            <RouterProvider router={router} />
          </RealtimeProvider>
        </QueryClientProvider>
      </ActiveProjectProvider>
    </ThemeProvider>,
  );
}

const ADMIN_INIT: InitializeResult = {
  protocol_version: PROTOCOL_VERSION,
  server_version: "0.1.0",
  capabilities: ["web"],
  role: "admin",
  actor_id: "alice",
};

const MAINT_INIT: InitializeResult = {
  ...ADMIN_INIT,
  maintenance_reason: "store schema drift detected on runs.open_findings",
};

const READY_STATUS: DaemonStatusView = {
  version: "0.1.0",
  uptime_secs: 42,
  sandbox_backend: "seatbelt",
  live_runs: 0,
  waiting_runs: 0,
  socket_path: "/tmp/yunta.sock",
};

const MAINT_STATUS: DaemonStatusView = {
  ...READY_STATUS,
  maintenance_reason: "store schema drift detected on runs.open_findings",
};

describe("AppShell maintenance gating and auth retry", () => {
  it("never polls daemon.status or run.list while unauthenticated, and awaits initialize refetch before clearing auth error", async () => {
    const authErr = new YuntaRpcError(
      {
        code: "unauthenticated",
        problem: "Authentication is required.",
        fix: "Sign in with yunta open.",
      },
      401,
    );
    let allowAuth = false;
    const initSpy = vi.spyOn(yuntaClient, "initialize").mockImplementation(async () => {
      if (!allowAuth) {
        throw authErr;
      }
      return ADMIN_INIT;
    });
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "run.list") return { items: [] } as never;
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderAppShell(queryClient);

    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "Sign in to continue" })).toBeTruthy();
    });

    expect(callSpy).not.toHaveBeenCalledWith("daemon.status", expect.anything());
    expect(callSpy).not.toHaveBeenCalledWith("run.list", expect.anything());

    // Clicking Retry while still unauthenticated keeps SessionRequiredScreen up without polling.
    const callsBeforeRetry = initSpy.mock.calls.length;
    fireEvent.click(screen.getByRole("button", { name: /retry session/i }));
    await waitFor(() => {
      expect(initSpy.mock.calls.length).toBeGreaterThan(callsBeforeRetry);
    });
    expect(screen.getByRole("heading", { name: "Sign in to continue" })).toBeTruthy();
    expect(callSpy).not.toHaveBeenCalledWith("daemon.status", expect.anything());

    // Once session becomes valid, clicking Retry resolves initialize first and restores workspace.
    allowAuth = true;
    fireEvent.click(screen.getByRole("button", { name: /retry session/i }));
    await waitFor(() => {
      expect(screen.getByText("Inbox workspace body")).toBeTruthy();
    });
    expect(callSpy).toHaveBeenCalledWith("daemon.status", {});
  });

  it("suppresses run.list in Maintenance Mode, polls every 5s, and auto-clears banner + invalidates workspace on CLI recovery", async () => {
    let inMaintenance = true;
    vi.spyOn(yuntaClient, "initialize").mockImplementation(async () =>
      inMaintenance ? MAINT_INIT : ADMIN_INIT,
    );
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") {
        return (inMaintenance ? MAINT_STATUS : READY_STATUS) as never;
      }
      if (method === "project.list") return { items: ["default=/repos/home"] } as never;
      if (method === "run.list") {
        return { items: [] } as never;
      }
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    const invalidateSpy = vi.spyOn(queryClient, "invalidateQueries");

    renderAppShell(queryClient);

    await waitFor(() => {
      expect(screen.getByText("Daemon is in Maintenance Mode")).toBeTruthy();
    });
    expect(screen.getByRole("link", { name: "Open Migrations" }).getAttribute("href")).toBe(
      "/daemon",
    );
    expect(callSpy).not.toHaveBeenCalledWith("run.list", expect.anything());

    // Simulate external CLI recovery (`yunta migrate --apply`): daemon.status omits maintenance_reason
    // while stale initQuery cache still has maintenance_reason until invalidated.
    inMaintenance = false;
    await act(async () => {
      await queryClient.refetchQueries({ queryKey: ["daemonStatus"] });
    });

    await waitFor(() => {
      expect(screen.queryByText("Daemon is in Maintenance Mode")).toBeNull();
    });

    // Verify recovery invalidated initialize, migrationPlan, runs, workflows, and config.
    const invalidatedKeys = invalidateSpy.mock.calls.map((args) =>
      JSON.stringify(args[0]?.queryKey),
    );
    expect(invalidatedKeys).toContain(JSON.stringify(["initialize"]));
    expect(invalidatedKeys).toContain(JSON.stringify(["migrationPlan"]));
    expect(invalidatedKeys).toContain(JSON.stringify(["runs"]));
    expect(invalidatedKeys).toContain(JSON.stringify(["run"]));
    expect(invalidatedKeys).toContain(JSON.stringify(["decision"]));
    expect(invalidatedKeys).toContain(JSON.stringify(["workflows"]));
    expect(invalidatedKeys).toContain(JSON.stringify(["config"]));

    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("run.list", { all: false });
    });
  });

  it("polls daemon.status every 5s during Maintenance Mode and stops polling after recovery", async () => {
    vi.useFakeTimers();
    let inMaintenance = true;
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(MAINT_INIT);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") {
        return (inMaintenance ? MAINT_STATUS : READY_STATUS) as never;
      }
      return { items: [] } as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderAppShell(queryClient);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(100);
    });
    const statusCallsInitial = callSpy.mock.calls.filter(([m]) => m === "daemon.status").length;
    expect(statusCallsInitial).toBeGreaterThanOrEqual(1);

    // After 5s, poll triggers while still in maintenance mode; this response clears maintenance.
    inMaintenance = false;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_100);
    });
    const statusCallsAfterRecovery = callSpy.mock.calls.filter(
      ([m]) => m === "daemon.status",
    ).length;
    expect(statusCallsAfterRecovery).toBeGreaterThan(statusCallsInitial);

    // After another 12s, polling must have stopped completely.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(12_000);
    });
    const statusCallsLater = callSpy.mock.calls.filter(([m]) => m === "daemon.status").length;
    expect(statusCallsLater).toBe(statusCallsAfterRecovery);
  });

  it("hides Start a new run in CommandPalette during Maintenance Mode and gates deep-link queries before initialize or during Maintenance", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(MAINT_INIT);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return MAINT_STATUS as never;
      return { items: [] } as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    const rootRoute = createRootRoute({
      component: () => (
        <AppShell>
          <Outlet />
        </AppShell>
      ),
    });
    const probeRoute = createRoute({
      getParentRoute: () => rootRoute,
      path: "/probe",
      component: () => (
        <div>
          <RunWindowPage
            runId="01JTESTRUN0000000000000001"
            decisionId="D-1"
            search={{ record: "receipt" }}
          />
          <KnowledgePage search={{ tab: "search", q: "audit" }} />
          <MergeQueueTab />
          <InitiativesTab />
        </div>
      ),
    });
    const router = createRouter({
      routeTree: rootRoute.addChildren([probeRoute]),
      history: createMemoryHistory({ initialEntries: ["/probe"] }),
    });
    (globalThis as unknown as { WebSocket: typeof IdleMockWebSocket }).WebSocket =
      IdleMockWebSocket;
    if (typeof globalThis.ResizeObserver === "undefined") {
      (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = class {
        observe() {}
        unobserve() {}
        disconnect() {}
      };
    }
    Element.prototype.scrollIntoView = () => {};

    render(
      <ThemeProvider>
        <QueryClientProvider client={queryClient}>
          <RealtimeProvider wsFactory={() => new IdleMockWebSocket() as unknown as WebSocket}>
            <RouterProvider router={router} />
          </RealtimeProvider>
        </QueryClientProvider>
      </ThemeProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText("Daemon is in Maintenance Mode")).toBeTruthy();
    });

    // Open command palette while in Maintenance Mode: "Start a new run…" must be hidden.
    fireEvent.click(screen.getByRole("button", { name: "Open command palette" }));
    await waitFor(() => {
      expect(screen.getByRole("dialog", { name: "Command palette" })).toBeTruthy();
    });
    expect(screen.queryByText(/Start a new run/i)).toBeNull();

    // None of the gated deep-link/background RPCs may be called in Maintenance Mode.
    for (const blockedMethod of [
      "run.get",
      "run.thread",
      "run.receipt",
      "decision.get",
      "knowledge.search",
      "merge_queue.status",
      "initiative.list",
    ]) {
      expect(callSpy).not.toHaveBeenCalledWith(blockedMethod, expect.anything());
    }
  });

  it("renders global project switcher, includes workflows in mobile nav, and treats worker/bridge_relay/deployer as read-only", async () => {
    window.localStorage.removeItem("yunta.web.activeProject");
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue({
      ...ADMIN_INIT,
      role: "bridge_relay",
    });
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") {
        return {
          items: ["default=/repos/home", "payments-api=/repos/payments", "billing-ui="],
        } as never;
      }
      return { items: [] } as never;
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderAppShell(queryClient);

    await waitFor(() => {
      expect(screen.getByText(/read-only session \(bridge_relay\)/i)).toBeTruthy();
    });

    const primary = screen.getByRole("navigation", { name: "Primary" });
    expect(Array.from(primary.querySelectorAll("a"), (a) => a.textContent)).toEqual([
      "Inbox",
      "Runs",
      "Workflows",
      "Delivery",
      "Health",
    ]);
    expect(primary.querySelector("button")).toBeNull();
    const mobileNav = screen.getByRole("navigation", { name: "Mobile navigation" });
    expect(mobileNav.querySelector('a[href="/editor"]')).toBeTruthy();
    expect(mobileNav.querySelector('a[href="/work?tab=queue"]')).toBeTruthy();
    expect(mobileNav.querySelector("button")?.textContent).toBe("More");

    const switcher = await screen.findByRole("button", { name: "Switch project, home" });
    expect(switcher.textContent).toContain("home");
    expect(switcher.outerHTML).not.toContain("/repos/");
    fireEvent.click(screen.getByRole("button", { name: "Page project, home" }));
    const picker = within(await screen.findByRole("dialog", { name: "Switch project" }));
    expect(
      picker.getByRole("button", { name: "Open home /repos/home without a workspace" }),
    ).toBeTruthy();
    expect(
      picker.getByRole("button", { name: "Open billing-ui without a workspace" }),
    ).toBeTruthy();
    expect(picker.queryByRole("button", { name: "Add project" })).toBeNull();
    expect(picker.queryByRole("link", { name: "Manage projects" })).toBeNull();
    const search = picker.getByRole("searchbox", { name: "Find project" });
    fireEvent.change(search, { target: { value: "missing" } });
    expect(picker.getByText(/No matching projects/)).toBeTruthy();
    fireEvent.change(search, { target: { value: "/REPOS/PAY" } });
    expect(picker.queryByRole("button", { name: /Open home/ })).toBeNull();
    fireEvent.click(
      picker.getByRole("button", { name: "Open payments-api /repos/payments without a workspace" }),
    );

    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Switch project, payments-api" })).toBe(switcher);
      expect(callSpy).toHaveBeenCalledWith("run.list", { all: false, project: "payments-api" });
    });
    window.localStorage.removeItem("yunta.web.activeProject");
  });

  it("names a single checkout, explains registration on its host and refreshes without changing projects", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const items = ["default=C:\\work\\store\\"];
    const rpc = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [...items] } as never;
      if (method === "organization.list")
        return { items: [], can_manage: true, can_create: true } as never;
      return { items: [] } as never;
    });
    renderAppShell(new QueryClient());
    const user = userEvent.setup();
    const trigger = await screen.findByRole("button", { name: "Switch project, store" });
    expect(trigger.outerHTML).not.toContain("C:\\");
    await user.click(trigger);
    const picker = within(await screen.findByRole("dialog", { name: "Switch project" }));
    expect(picker.getByRole("tab", { name: "Projects", selected: true })).toBeTruthy();
    expect(picker.queryByRole("searchbox")).toBeNull();
    expect(picker.getByRole("link", { name: "Project settings" }).getAttribute("href")).toBe(
      "/settings/project",
    );
    const current = { name: "Open store C:\\work\\store\\ without a workspace", current: true };
    expect(picker.getByRole("button", current).textContent).toContain("C:\\work\\store\\");
    await user.click(await picker.findByRole("button", { name: "Add project" }));
    expect(picker.getByText("yunta project add shop /srv/shop")).toBeTruthy();
    expect(picker.getByRole("link", { name: "Manage projects" }).getAttribute("href")).toBe(
      "/settings/projects",
    );
    expect(document.activeElement).toBe(picker.getByRole("textbox", { name: "Project name" }));
    expect(picker.getByRole("textbox", { name: "Checkout path" })).toBeTruthy();
    items.push("shop=/srv/shop");
    await user.click(picker.getByRole("button", { name: "Refresh" }));
    expect(
      await picker.findByRole("button", { name: "Open shop /srv/shop without a workspace" }),
    ).toBeTruthy();
    expect(picker.getByRole("button", current)).toBeTruthy();
    expect(rpc).not.toHaveBeenCalledWith("project.add", expect.anything());
    await user.keyboard("{Escape}");
    await waitFor(() => expect(document.activeElement).toBe(trigger));
  });

  it("registers only a new name and an absolute host path, then guards the switch", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const items = ["default=/home/team/shop", "api=/srv/api"];
    let refuse = true;
    const rpc = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [...items] } as never;
      if (method === "organization.list") return { items: [], can_create: true } as never;
      if (method === "project.add") {
        if (refuse)
          throw new YuntaRpcError({
            code: "conflict",
            problem: "That project name is already in use.",
            data: { path: "/private/unrelated-checkout" },
          });
        if ("name" in params && "path" in params) items.push(`${params.name}=${params.path}`);
        return { ok: true } as never;
      }
      return { items: [] } as never;
    });
    renderAppShell(new QueryClient(), "guarded");
    const user = userEvent.setup({ delay: null });
    const trigger = await screen.findByRole("button", { name: "Switch project, shop" });
    await user.click(trigger);
    const picker = within(await screen.findByRole("dialog", { name: "Switch project" }));
    await user.click(await picker.findByRole("button", { name: "Add project" }));
    const name = picker.getByRole("textbox", { name: "Project name" });
    const path = picker.getByRole("textbox", { name: "Checkout path" });
    const submit = picker.getByRole("button", { name: "Add and open" });
    await user.type(name, "new-shop");
    await user.click(submit);
    expect(path.matches(":invalid")).toBe(true);
    expect(rpc).not.toHaveBeenCalledWith("project.add", expect.anything());
    await user.clear(name);
    await user.type(name, "api");
    await user.type(path, "/repos/api");
    await user.click(submit);
    expect(picker.getByRole("alert").textContent).toMatch(/name is already in use/i);
    await user.clear(name);
    await user.type(name, "store");
    await user.clear(path);
    await user.type(path, "../store");
    await user.click(submit);
    expect(picker.getByRole("alert").textContent).toMatch(/absolute path/i);
    expect(rpc).not.toHaveBeenCalledWith("project.add", expect.anything());
    await user.clear(path);
    await user.type(path, "C:\\work\\Shop Front");
    await user.click(submit);
    await waitFor(() =>
      expect(picker.getByRole("alert").textContent).toMatch(/name is already in use/i),
    );
    expect(screen.queryByText(/unrelated-checkout/)).toBeNull();
    expect(window.localStorage.getItem("yunta.web.activeProject")).toBeNull();
    refuse = false;
    await user.clear(name);
    await user.type(name, "frontend");
    await user.click(submit);
    const confirm = within(await screen.findByRole("dialog", { name: "Discard unsaved changes?" }));
    expect(rpc).toHaveBeenCalledWith("project.add", {
      name: "frontend",
      path: "C:\\work\\Shop Front",
      create_only: true,
    });
    await user.click(confirm.getByRole("button", { name: "Cancel" }));
    expect(window.localStorage.getItem("yunta.web.activeProject")).toBeNull();
    await user.click(trigger);
    expect(
      await screen.findByRole("button", {
        name: "Open frontend C:\\work\\Shop Front without a workspace",
      }),
    ).toBeTruthy();
  });

  it("refreshes the list after dismissal without moving the person to the new checkout", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const items = ["default=/home/team/app"];
    let finish!: () => void;
    const pending = new Promise<void>((resolve) => {
      finish = resolve;
    });
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [...items] } as never;
      if (method === "organization.list") return { items: [], can_create: true } as never;
      if (method === "project.add") {
        await pending;
        items.push("shop=/srv/shop");
        return { ok: true } as never;
      }
      return { items: [] } as never;
    });
    renderAppShell(new QueryClient());
    const user = userEvent.setup({ delay: null });
    const trigger = await screen.findByRole("button", { name: "Switch project, app" });
    await user.click(trigger);
    const picker = within(await screen.findByRole("dialog", { name: "Switch project" }));
    await user.click(await picker.findByRole("button", { name: "Add project" }));
    await user.type(picker.getByRole("textbox", { name: "Project name" }), "shop");
    await user.type(picker.getByRole("textbox", { name: "Checkout path" }), "/srv/shop{Enter}");
    await user.click(await picker.findByRole("button", { name: "Close dialog" }));
    await user.click(trigger);
    finish();
    expect(
      await screen.findByRole("button", { name: "Open shop /srv/shop without a workspace" }),
    ).toBeTruthy();
    expect(window.localStorage.getItem("yunta.web.activeProject")).toBeNull();
  });

  it.each([{ rows: [] }, { rows: ["shop=/srv/reassigned"] }])(
    "opens only the registered name and checkout when the list returns $rows",
    async ({ rows }) => {
      vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
      let registered = false;
      vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
        if (method === "daemon.status") return READY_STATUS as never;
        if (method === "organization.list") return { items: [], can_create: true } as never;
        if (method === "project.list" && registered) return { items: rows } as never;
        if (method === "project.add") {
          registered = true;
          return { ok: true } as never;
        }
        return { items: [] } as never;
      });
      renderAppShell(new QueryClient());
      const user = userEvent.setup({ delay: null });
      await user.click(
        await screen.findByRole("button", { name: "Switch project, Choose project" }),
      );
      const picker = within(await screen.findByRole("dialog", { name: "Switch project" }));
      await user.click(await picker.findByRole("button", { name: "Add project" }));
      await user.type(picker.getByRole("textbox", { name: "Project name" }), "shop");
      await user.type(picker.getByRole("textbox", { name: "Checkout path" }), "/srv/shop{Enter}");
      expect(await picker.findByText(/Project registered. Refresh/)).toBeTruthy();
      expect(window.localStorage.getItem("yunta.web.activeProject")).toBeNull();
    },
  );

  it("separates a failed lookup from an empty catalog and never falls back from a missing selection", async () => {
    window.localStorage.setItem("yunta.web.activeProject", "removed");
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    let reject!: (error: Error) => void;
    const pending = new Promise<never>((_, fail) => {
      reject = fail;
    });
    let projects: string[] | null = null;
    const rpc = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return projects ? ({ items: projects } as never) : pending;
      return { items: [] } as never;
    });
    renderAppShell(new QueryClient({ defaultOptions: { queries: { retry: false } } }));
    fireEvent.click(await screen.findByRole("button", { name: /^Switch project,/ }));
    const picker = within(await screen.findByRole("dialog", { name: "Switch project" }));
    expect(picker.getByRole("status", { name: "Loading projects" })).toBeTruthy();
    reject(new YuntaRpcError({ code: "unavailable", problem: "Cannot list projects." }));
    expect(await picker.findByText("Cannot list projects.")).toBeTruthy();
    expect(picker.queryByText(/No matching projects/)).toBeNull();
    projects = [];
    fireEvent.click(picker.getByRole("button", { name: "Retry" }));
    expect(await picker.findByText(/No projects are available to your account/)).toBeTruthy();
    projects = ["default=/srv/home"];
    fireEvent.click(picker.getByRole("button", { name: "Refresh" }));
    expect(
      await picker.findByRole("button", { name: "Open home /srv/home without a workspace" }),
    ).toBeTruthy();
    expect(picker.queryByRole("button", { current: true })).toBeNull();
    expect(picker.queryByRole("link", { name: "Project settings" })).toBeNull();
    expect(window.localStorage.getItem("yunta.web.activeProject")).toBe("removed");
    expect(rpc).not.toHaveBeenCalledWith("run.list", expect.anything());
  });

  it("distinguishes a default folder from a project with the same name and drops stale paths on denial", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    let denied = false;
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") {
        if (denied)
          throw new YuntaRpcError({ code: "forbidden", problem: "Project access denied." });
        return { items: ["shop=/srv/other", "default=/home/team/shop"] } as never;
      }
      return { items: [] } as never;
    });
    renderAppShell(new QueryClient({ defaultOptions: { queries: { retry: false } } }));
    fireEvent.click(await screen.findByRole("button", { name: "Switch project, shop (default)" }));
    const picker = within(await screen.findByRole("dialog", { name: "Switch project" }));
    expect(
      picker.getByRole("button", {
        name: "Open shop (default) /home/team/shop without a workspace",
        current: true,
      }),
    ).toBeTruthy();
    expect(
      picker.getByRole("button", { name: "Open shop /srv/other without a workspace" }),
    ).toBeTruthy();
    denied = true;
    fireEvent.click(picker.getByRole("button", { name: "Refresh" }));
    expect(await picker.findByText("Project access denied.")).toBeTruthy();
    expect(picker.queryByRole("button", { name: /Open shop/ })).toBeNull();
    expect(screen.queryByText(/\/home\/team|\/srv\/other/)).toBeNull();
  });

  it("checks access per workspace, including the overview target, and guards an explicit exit", async () => {
    const selection = JSON.stringify({ activeWorkspace: "one", activeProject: "api" });
    window.localStorage.setItem("yunta.web.workspaceProject", selection);
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: ["api="] } as never;
      if (method === "organization.list")
        return { items: [], can_manage: true, can_create: false } as never;
      if (method === "workspace.list")
        return {
          can_manage: true,
          items: [
            {
              id: "one",
              name: "Shop",
              projects: ["secret", "api"],
              project_access: { api: "read" },
            },
            {
              id: "two",
              name: "Shop",
              projects: ["api"],
              project_access: { api: "run" },
              can_manage: true,
              can_configure: false,
            },
            { id: "three", name: "Three", projects: ["api"], project_access: {} },
          ],
        } as never;
      return { items: [] } as never;
    });
    renderAppShell(new QueryClient(), "guarded");
    const user = userEvent.setup();
    const switcher = await screen.findByRole("button", {
      name: "Switch project, api in Shop (one)",
    });
    expect(within(switcher).getByText("in Shop (one)")).toBeTruthy();
    const opener = screen.getByRole("button", { name: "Page project, api" });
    await user.click(opener);
    const picker = within(await screen.findByRole("dialog", { name: "Switch project" }));
    expect(picker.queryByText("secret")).toBeNull();
    expect(picker.queryByRole("button", { name: "Add project" })).toBeNull();
    expect(picker.queryByRole("link", { name: "Manage projects" })).toBeNull();
    await user.tab();
    expect(document.activeElement).toBe(picker.getByRole("tab", { name: "Projects" }));
    await user.keyboard("{ArrowRight}");
    expect(picker.getByRole("tab", { name: "Workspaces", selected: true })).toBeTruthy();
    expect(
      picker.getByRole("button", { name: "Open api read access in Shop (one)", current: true }),
    ).toBeTruthy();
    expect(
      picker
        .getByRole("button", { name: "Open api run access in Shop (two)" })
        .getAttribute("aria-current"),
    ).not.toBe("true");
    expect(picker.queryByRole("button", { name: /^Open api .* in Three$/ })).toBeNull();
    expect(picker.queryByRole("button", { name: "Open Three overview" })).toBeNull();
    expect(picker.getByRole("button", { name: "Members of Shop (two)" })).toBeTruthy();
    expect(picker.getByRole("button", { name: "Edit Three" })).toBeTruthy();
    expect(picker.queryByText("secret")).toBeNull();
    await user.click(picker.getByRole("tab", { name: "Projects" }));
    await user.click(picker.getByRole("button", { name: "Leave workspace" }));
    const confirm = within(await screen.findByRole("dialog", { name: "Discard unsaved changes?" }));
    expect(confirm.getByText("Switching discards your draft.")).toBeTruthy();
    await user.click(confirm.getByRole("button", { name: "Cancel" }));
    expect(window.localStorage.getItem("yunta.web.workspaceProject")).toBe(selection);
    await waitFor(() => expect(document.activeElement).toBe(opener));
  });

  it("keeps shared projects scoped, counts only actionable work and reacts to a grant change", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "shop", activeProject: "api" }),
    );
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue({ ...ADMIN_INIT, role: "approver" });
    let readOnly = false;
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workspace.list")
        return {
          can_manage: false,
          items: [
            {
              id: "shop",
              name: "Shop",
              projects: ["api"],
              project_access: { api: readOnly ? "read" : "approve" },
              members: [],
            },
          ],
        } as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list")
        return {
          items: ["shop", "other"].map((workspace) => ({
            id: workspace,
            project: "api",
            target: { project_id: "api", workspace },
            revision: 1,
            workflow: "ship",
            status: "waiting",
            request: `Review ${workspace}`,
            route: {
              nodes: [
                { path: "build", standing: { kind: "done" }, in_walk: true },
                { path: "release", standing: { kind: "waiting", on: "gate" }, in_walk: true },
              ],
            },
            decisions: [
              { id: "gate", open: true, node: "release", kind: "gate", can_resolve: true },
            ],
            findings: [],
          })),
        } as never;
      if (method === "decision.get")
        return {
          id: "gate",
          run: "shop",
          revision: 1,
          node: "release",
          open: true,
          kind: "gate",
          question: "Ready to release?",
          diff_files: { "src/api.ts": [[4, "line"]] },
          findings: [
            { id: "f1", severity: "major", summary: "Missing retry test", settled: false },
          ],
        } as never;
      if (method === "work.list")
        return {
          items: [
            {
              id: "pending",
              workspace: "shop",
              project: "api",
              actor: "bob",
              request: "Ship this change",
              status: "requested",
              workflow: "ship",
              can_respond: !readOnly,
            },
            {
              id: "another",
              workspace: "shop",
              project: "api",
              actor: "bob",
              request: "Someone else's task",
              status: "requested",
              workflow: "ship",
              can_respond: false,
            },
            {
              id: "other-project",
              workspace: "shop",
              project: "docs",
              actor: "bob",
              request: "Unrelated request",
              status: "ready",
              workflow: "ship",
              can_respond: true,
            },
          ],
        } as never;
      return { items: [] } as never;
    });
    renderAppShell(queryClient, "inbox");
    expect(await screen.findByText("Review shop")).toBeTruthy();
    expect(screen.queryByText("Review other")).toBeNull();
    expect(await screen.findByText("Ship this change")).toBeTruthy();
    expect(screen.queryByText("Someone else's task")).toBeNull();
    expect(screen.queryByText("Unrelated request")).toBeNull();
    expect(screen.getByText("2 cases need your attention")).toBeTruthy();
    const inbox = { name: "Inbox, 2 cases need you: 2 wait for your answer" };
    expect(screen.getAllByRole("link", inbox).length).toBeGreaterThan(0);
    expect(screen.getByRole("link", { name: "New run" })).toBeTruthy();
    expect(await screen.findByText("Ready to release?")).toBeTruthy();
    expect(
      screen.getByRole("list", { name: "Workflow progress" }).querySelector('[aria-current="step"]')
        ?.textContent,
    ).toContain("release");
    expect(screen.getByRole("link", { name: /What changed/ }).getAttribute("href")).toMatch(
      /place=file(%3A|:)src(%2F|\/)api.ts/i,
    );
    expect(screen.getByRole("link", { name: /Missing retry test/ }).getAttribute("href")).toContain(
      "place=findings",
    );
    expect(screen.getByRole("link", { name: /Review changes/ }).getAttribute("href")).toContain(
      "/runs/shop/decisions/gate",
    );
    readOnly = true;
    await act(async () => {
      await queryClient.invalidateQueries();
    });
    expect(await screen.findByText("Waiting for an operator", { exact: false })).toBeTruthy();
    expect(screen.queryByText("Ship this change")).toBeNull();
    expect(screen.queryByRole("link", { name: /Review changes/ })).toBeNull();
    expect(screen.getByRole("link", { name: "Inspect" })).toBeTruthy();
    expect(screen.queryByRole("link", { name: "New run" })).toBeNull();
    expect(screen.queryByText("Review other")).toBeNull();
  });

  it("keeps the workspace and project together across reloads and handles lost access without switching targets", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    let authorized = true;
    const list = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list")
        return { items: ["api=/repos/api", "tools=/repos/tools"] } as never;
      if (method === "workspace.list")
        return {
          can_manage: false,
          items: authorized
            ? [
                {
                  id: "payments",
                  name: "Payments",
                  projects: ["api"],
                  members: [{ subject: "alice", access: "read", project: "api" }],
                },
              ]
            : [],
        } as never;
      if (method === "workspace.workflows") return { workspace: "payments", items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      return {} as never;
    });
    renderAppShell(new QueryClient());
    fireEvent.click(await screen.findByRole("button", { name: "Switch project, Choose project" }));
    const tabs = await screen.findByRole("tab", { name: "Workspaces" });
    expect(screen.queryByRole("button", { name: /Open default/i })).toBeNull();
    await userEvent.click(tabs);
    const open = await screen.findByRole("button", { name: "Open api read access in Payments" });
    expect(screen.queryByRole("button", { name: "New workspace" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Edit Payments" })).toBeNull();
    expect(screen.getByText("read")).toBeTruthy();
    fireEvent.click(open);
    const project = await screen.findByRole("button", { name: "Switch project, api in Payments" });
    expect(screen.getByRole("button", { name: "Page project, api" })).toBeTruthy();
    fireEvent.click(project);
    const picker = within(await screen.findByRole("dialog", { name: "Switch project" }));
    expect(
      picker.getByRole("button", { name: "Open api read access in Payments", current: true })
        .textContent,
    ).not.toContain("/repos");
    expect(
      picker
        .getByRole("button", { name: "Open api /repos/api without a workspace" })
        .getAttribute("aria-current"),
    ).not.toBe("true");
    await waitFor(() =>
      expect(list).toHaveBeenCalledWith("run.list", { all: false, project: "api" }),
    );
    cleanup();
    renderAppShell(new QueryClient());
    expect(
      await screen.findByRole("button", { name: "Switch project, api in Payments" }),
    ).toBeTruthy();
    cleanup();
    authorized = false;
    list.mockClear();
    renderAppShell(new QueryClient());
    expect(await screen.findByText(/selected workspace or project is unavailable/i)).toBeTruthy();
    expect(screen.getByRole("button", { name: "Switch project, Unavailable" })).toBeTruthy();
    expect(screen.queryByRole("link", { name: "New run" })).toBeNull();
    expect(list).not.toHaveBeenCalledWith("run.list", expect.anything());
    await userEvent.click(screen.getByRole("button", { name: "Choose a project" }));
    const standalone = await screen.findByRole("button", {
      name: "Open api /repos/api without a workspace",
    });
    expect(screen.queryByRole("button", { name: "Open api read access in Payments" })).toBeNull();
    fireEvent.click(standalone);
    await waitFor(() =>
      expect(list).toHaveBeenCalledWith("run.list", { all: false, project: "api" }),
    );
    await waitFor(() =>
      expect(document.activeElement).toBe(
        screen.getByRole("button", { name: "Switch project, api" }),
      ),
    );
    expect(window.localStorage.getItem("yunta.web.workspaceProject")).toBeNull();
    expect(window.localStorage.getItem("yunta.web.activeProject")).toBe("api");
  });

  it("starts multi-project initiatives within the active workspace", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "shop", activeProject: "api" }),
    );
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workspace.list")
        return {
          can_manage: true,
          items: [
            {
              id: "shop",
              name: "Shop",
              projects: ["api"],
              can_manage: true,
              can_configure: true,
              project_access: { api: "approve" },
            },
          ],
        } as never;
      if (method === "initiative.list")
        return {
          initiatives: [
            {
              id: "checkout",
              state: "defined",
              description: "Update checkout",
              updated_at_ms: 1,
              stages: [],
            },
          ],
        } as never;
      if (method === "initiative.start") return {} as never;
      throw new Error(`Unexpected ${method}`);
    });
    render(
      <ActiveProjectProvider>
        <QueryClientProvider client={new QueryClient()}>
          <InitiativesTab />
        </QueryClientProvider>
      </ActiveProjectProvider>,
    );
    fireEvent.click(await screen.findByRole("button", { name: "Start" }));
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("initiative.start", { id: "checkout", workspace: "shop" }),
    );
  });

  it("handles non-401 initialize errors explicitly with Retry instead of leaving workspaceReady false", async () => {
    let failInit = true;
    const initErr = new YuntaRpcError(
      {
        code: "unavailable",
        rule: "daemon_unreachable",
        problem: "Cannot reach the Yunta daemon.",
        fix: "Start the daemon and retry.",
      },
      503,
    );
    vi.spyOn(yuntaClient, "initialize").mockImplementation(async () => {
      if (failInit) {
        throw initErr;
      }
      return ADMIN_INIT;
    });
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "run.list") return { items: [] } as never;
      return { items: [] } as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderAppShell(queryClient, "inbox");

    await waitFor(
      () => {
        expect(screen.getByRole("heading", { name: "Workspace unavailable" })).toBeTruthy();
      },
      { timeout: 3_000 },
    );
    expect(screen.getByRole("alert").textContent).toContain("Cannot reach the Yunta daemon.");
    expect(screen.getByRole("alert").textContent).toContain("Start the daemon and retry.");
    expect(screen.queryByText("You're caught up")).toBeNull();

    failInit = false;
    fireEvent.click(screen.getByRole("button", { name: /retry/i }));

    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "Inbox" })).toBeTruthy();
    });
    expect(screen.queryByRole("heading", { name: "Workspace unavailable" })).toBeNull();
  });

  it("surfaces CommandPalette run/workflow query failures inline instead of silent empty state", async () => {
    if (typeof globalThis.ResizeObserver === "undefined") {
      (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = class {
        observe() {}
        unobserve() {}
        disconnect() {}
      };
    }
    Element.prototype.scrollIntoView = () => {};

    let failRuns = true;
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: ["default=/repos/home"] } as never;
      if (method === "run.list") {
        if (failRuns) {
          throw new YuntaRpcError({
            code: "unavailable",
            problem: "Could not load runs for palette.",
            fix: "Retry shortly.",
          });
        }
        return { items: [] } as never;
      }
      if (method === "workflow.list") return { items: [] } as never;
      return { items: [] } as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderAppShell(queryClient);

    await waitFor(() => {
      expect(screen.getByText("Inbox workspace body")).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Open command palette" }));
    const dialog = await screen.findByRole("dialog", { name: "Command palette" });
    await waitFor(() => {
      expect(dialog.textContent).toContain("Could not load runs for palette.");
    });

    failRuns = false;
    const retryBtn = Array.from(dialog.querySelectorAll("button")).find((b) =>
      /retry/i.test(b.textContent ?? ""),
    );
    expect(retryBtn).toBeDefined();
    fireEvent.click(retryBtn as HTMLElement);
    await waitFor(() => {
      expect(dialog.textContent).not.toContain("Could not load runs for palette.");
    });
  });
});
