// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type {
  DaemonStatusView,
  InitializeResult,
  PreflightReport,
  ProjectInitView,
  WorkflowSummaryView,
} from "../../protocol/generated";
import { StartRunDialog } from "./StartRunDialog";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

function renderWithRouter(ui: ReactNode, queryClient: QueryClient) {
  const rootRoute = createRootRoute({ component: () => <>{ui}</> });
  const todayRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/today",
    component: () => null,
  });
  const settingsRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/settings/$scope",
    component: () => null,
  });
  const daemonRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/daemon",
    component: () => null,
  });
  const providersRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/providers",
    component: () => null,
  });
  const runDetailRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/runs/$runId",
    component: () => null,
  });
  const router = createRouter({
    routeTree: rootRoute.addChildren([
      todayRoute,
      settingsRoute,
      daemonRoute,
      providersRoute,
      runDetailRoute,
    ]),
    history: createMemoryHistory({ initialEntries: ["/today"] }),
  });

  return {
    router,
    ...render(
      <QueryClientProvider client={queryClient}>
        <RouterProvider router={router} />
      </QueryClientProvider>,
    ),
  };
}

const READY_STATUS: DaemonStatusView = {
  version: "0.1.0",
  uptime_secs: 10,
  sandbox_backend: "seatbelt",
  live_runs: 0,
  waiting_runs: 0,
  socket_path: "/tmp/yunta.sock",
};

const WORKFLOWS: WorkflowSummaryView[] = [
  {
    name: "ship",
    place: { kind: "project" },
    description: "Ship changes",
    node_count: 2,
  },
];

const UNINIT_PREFLIGHT: PreflightReport = {
  workflow: "ship",
  ok: false,
  base_sha: "abc123",
  project_initialized: false,
  errors: ["[project_not_initialized] missing .yunta/config.yaml"],
  warnings: [],
  issues: [
    {
      kind: { code: "project_not_initialized" },
      message: "repository is not initialized (missing `.yunta/config.yaml`)",
      fix: "run `yunta init`",
      remediation: { kind: "init_project" },
    },
    {
      kind: { code: "missing_runners", runners: ["builder"] },
      message: "workflow `ship` requires undeclared runner: builder",
      fix: "run `yunta init`",
      remediation: { kind: "init_project" },
    },
  ],
};

const GREEN_PREFLIGHT: PreflightReport = {
  workflow: "ship",
  ok: true,
  base_sha: "abc123",
  project_initialized: true,
  errors: [],
  warnings: [],
  issues: [],
};

const INIT_PREVIEW: ProjectInitView = {
  ok: true,
  dry_run: true,
  wrote_config: false,
  project_root: "/tmp/repo",
  primary_provider: "claude",
  detected_providers: ["claude"],
  test_command: "cargo test",
  read_allow: [],
  config_yaml: "runners:\n  builder:\n    provider: claude\n",
};

describe("StartRunDialog", () => {
  it("fires zero background RPCs while closed", async () => {
    const initSpy = vi.spyOn(yuntaClient, "initialize");
    const callSpy = vi.spyOn(yuntaClient, "call");
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });

    renderWithRouter(<StartRunDialog open={false} onOpenChange={vi.fn()} />, queryClient);

    await Promise.resolve();
    expect(initSpy).not.toHaveBeenCalled();
    expect(callSpy).not.toHaveBeenCalled();
  });

  it("guides Admin through inline project.init preview, unlocks preflight, and starts the run", async () => {
    let initialized = false;
    const adminInit: InitializeResult = {
      protocol_version: 1,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") return { items: WORKFLOWS } as never;
      if (method === "run.preflight") {
        return (initialized ? GREEN_PREFLIGHT : UNINIT_PREFLIGHT) as never;
      }
      if (method === "project.init") {
        const p = params as { dry_run?: boolean };
        if (p.dry_run) return INIT_PREVIEW as never;
        initialized = true;
        return { ...INIT_PREVIEW, dry_run: false, wrote_config: true } as never;
      }
      if (method === "run.start") {
        return { id: "01JTESTRUN0000000000000001" } as never;
      }
      return {} as never;
    });

    const onOpenChange = vi.fn();
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderWithRouter(<StartRunDialog open onOpenChange={onOpenChange} />, queryClient);

    await waitFor(() => {
      expect(screen.getByText("Project setup required")).toBeTruthy();
      expect(screen.getByText("claude")).toBeTruthy();
      expect(screen.getByText("cargo test")).toBeTruthy();
    });

    const startBtn = screen.getByRole("button", { name: "Start run" }) as HTMLButtonElement;
    expect(startBtn.disabled).toBe(true);

    fireEvent.click(screen.getByRole("button", { name: "Initialize project config" }));

    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("project.init", { dry_run: false });
    });
    await waitFor(() => {
      expect(
        (screen.getByRole("button", { name: "Start run" }) as HTMLButtonElement).disabled,
      ).toBe(false);
    });

    fireEvent.click(screen.getByRole("button", { name: "Start run" }));
    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("run.start", {
        workflow: "ship",
        request: null,
        ask_always: false,
      });
    });
    expect(onOpenChange).toHaveBeenCalledWith(false);
  });

  it("shows read-only Admin guidance without calling project.init for non-Admin Runner sessions", async () => {
    const runnerInit: InitializeResult = {
      protocol_version: 1,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "runner",
      actor_id: "bob",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(runnerInit);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") return { items: WORKFLOWS } as never;
      if (method === "run.preflight") return UNINIT_PREFLIGHT as never;
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, queryClient);

    await waitFor(() => {
      expect(screen.getByText(/ask a project admin to initialize/i)).toBeTruthy();
    });
    expect(screen.getByRole("button", { name: "View Project Settings" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Initialize project config" })).toBeNull();
    expect(callSpy).not.toHaveBeenCalledWith("project.init", expect.anything());
  });

  it("renders ConfigInvalid location, MaintenanceRequired action, and raced run.start remediation CTAs", async () => {
    const adminInit: InitializeResult = {
      protocol_version: 1,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);

    let preflightResponse: PreflightReport = {
      workflow: "ship",
      ok: false,
      base_sha: "abc123",
      errors: ["invalid yaml"],
      warnings: [],
      issues: [
        {
          kind: {
            code: "config_invalid",
            scope: "project",
            path: ".yunta/config.yaml",
            line: 7,
            column: 3,
          },
          message: "project config `.yunta/config.yaml` is invalid",
          fix: "fix syntax error",
        },
        {
          kind: { code: "maintenance_required" },
          message: "storage migration pending",
          fix: "apply migrations",
          remediation: { kind: "run_migrate" },
        },
      ],
    };

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") return { items: WORKFLOWS } as never;
      if (method === "run.preflight") return preflightResponse as never;
      if (method === "run.start") {
        throw new YuntaRpcError({
          code: "invalid",
          rule: "config_invalid",
          fix: "Repair .yunta/config.yaml before starting.",
        });
      }
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, queryClient);

    await waitFor(() => {
      expect(screen.getByText(".yunta/config.yaml:7:3")).toBeTruthy();
    });
    expect(screen.getByRole("button", { name: "Open Project Settings" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Open Migration panel" })).toBeTruthy();

    // Now test defensive raced run.start fallback when preflight initially returned ok: true.
    preflightResponse = GREEN_PREFLIGHT;
    await queryClient.refetchQueries({ queryKey: ["preflight"] });
    await waitFor(() => {
      expect(
        (screen.getByRole("button", { name: "Start run" }) as HTMLButtonElement).disabled,
      ).toBe(false);
    });

    fireEvent.click(screen.getByRole("button", { name: "Start run" }));
    await waitFor(() => {
      expect(screen.getByText("Repair .yunta/config.yaml before starting.")).toBeTruthy();
    });
    expect(screen.getByRole("button", { name: "Open Project Settings" })).toBeTruthy();
  });

  it("offers inline project initialization when a fresh repository has zero workflows and absent project config", async () => {
    let initialized = false;
    const adminInit: InitializeResult = {
      protocol_version: 1,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") {
        return { items: initialized ? WORKFLOWS : [] } as never;
      }
      if (method === "config.get") {
        return {
          scope: "project",
          source: initialized ? INIT_PREVIEW.config_yaml : "",
          revision: initialized ? "rev-init-1" : null,
        } as never;
      }
      if (method === "project.init") {
        const p = params as { dry_run?: boolean };
        if (p.dry_run) return INIT_PREVIEW as never;
        initialized = true;
        return { ...INIT_PREVIEW, dry_run: false, wrote_config: true } as never;
      }
      if (method === "run.preflight") {
        return GREEN_PREFLIGHT as never;
      }
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, queryClient);

    await waitFor(() => {
      expect(screen.getByText("Project setup required")).toBeTruthy();
      expect(screen.getByText("claude")).toBeTruthy();
    });
    expect(callSpy).not.toHaveBeenCalledWith("run.preflight", expect.anything());

    fireEvent.click(screen.getByRole("button", { name: "Initialize project config" }));

    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("project.init", { dry_run: false });
      expect(
        (screen.getByRole("button", { name: "Start run" }) as HTMLButtonElement).disabled,
      ).toBe(false);
    });
  });

  it("renders projectConfigQuery.error in an ErrorBanner when zero workflows exist", async () => {
    const adminInit: InitializeResult = {
      protocol_version: 1,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") return { items: [] } as never;
      if (method === "config.get") {
        throw new YuntaRpcError({
          code: "invalid",
          rule: "io",
          fix: "Check file permissions on .yunta/config.yaml.",
        });
      }
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, queryClient);

    await waitFor(() => {
      expect(screen.getByText("Check file permissions on .yunta/config.yaml.")).toBeTruthy();
    });
  });
});
