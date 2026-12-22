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
import { type ReactNode, useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ActiveProjectProvider, useActiveProject } from "../../lib/project";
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
  window.localStorage.clear();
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

function ProjectScopeHarness() {
  const { setActiveProject } = useActiveProject();
  const [open, setOpen] = useState(true);
  return (
    <>
      <button type="button" onClick={() => setActiveProject("proj-a")}>
        Project A
      </button>
      <button type="button" onClick={() => setActiveProject("proj-b")}>
        Project B
      </button>
      <button type="button" onClick={() => setOpen((v) => !v)}>
        Toggle Dialog
      </button>
      <StartRunDialog open={open} onOpenChange={setOpen} />
    </>
  );
}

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

  it("validates required request locally on yunta/fix with readiness preflight and zero keystroke RPCs", async () => {
    const adminInit: InitializeResult = {
      protocol_version: 1,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);

    const fixWorkflow: WorkflowSummaryView[] = [
      {
        name: "yunta/fix",
        place: { kind: "project" },
        description: "Fix a bug",
        node_count: 4,
      },
    ];
    const fixPreflight: PreflightReport = {
      workflow: "yunta/fix",
      ok: true,
      base_sha: "abc123",
      project_initialized: true,
      errors: [],
      warnings: [],
      issues: [],
      inputs: [
        {
          name: "request",
          kind: { type: "text" },
          required: true,
          description: "What needs to be fixed",
          is_request: true,
        },
      ],
    };

    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") return { items: fixWorkflow } as never;
      if (method === "run.preflight") return fixPreflight as never;
      if (method === "run.start") return { id: "01JTESTRUN0000000000000002" } as never;
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, queryClient);

    await waitFor(() => {
      expect(screen.getByText("Preflight checks passed for yunta/fix.")).toBeTruthy();
    });
    expect(callSpy).toHaveBeenCalledWith("run.preflight", {
      workflow: "yunta/fix",
      mode: "readiness",
    });

    const preflightCallsBeforeTyping = callSpy.mock.calls.filter(
      ([m]) => m === "run.preflight",
    ).length;
    const reqBox = screen.getByPlaceholderText("What needs to be fixed") as HTMLTextAreaElement;
    expect(reqBox.getAttribute("aria-required")).toBe("true");
    expect(screen.getByText("Required to start: request")).toBeTruthy();
    expect((screen.getByRole("button", { name: "Start run" }) as HTMLButtonElement).disabled).toBe(
      true,
    );

    fireEvent.change(reqBox, { target: { value: "Fix crash on empty config" } });

    expect(callSpy.mock.calls.filter(([m]) => m === "run.preflight").length).toBe(
      preflightCallsBeforeTyping,
    );
    expect((screen.getByRole("button", { name: "Start run" }) as HTMLButtonElement).disabled).toBe(
      false,
    );

    fireEvent.click(screen.getByRole("button", { name: "Start run" }));
    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("run.start", {
        workflow: "yunta/fix",
        request: "Fix crash on empty config",
        ask_always: false,
      });
    });
  });

  it("renders required custom inputs for merge-repair with optional request", async () => {
    const adminInit: InitializeResult = {
      protocol_version: 1,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);

    const mergeWorkflows: WorkflowSummaryView[] = [
      {
        name: "yunta/merge-repair",
        place: { kind: "project" },
        description: "Repair merge conflicts",
        node_count: 3,
      },
    ];
    const mergePreflight: PreflightReport = {
      workflow: "yunta/merge-repair",
      ok: true,
      base_sha: "abc123",
      project_initialized: true,
      errors: [],
      warnings: [],
      issues: [],
      inputs: [
        {
          name: "guard-baseline-sha",
          kind: { type: "text" },
          required: true,
        },
        {
          name: "branch-name",
          kind: { type: "text" },
          required: true,
        },
      ],
    };

    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") return { items: mergeWorkflows } as never;
      if (method === "run.preflight") return mergePreflight as never;
      if (method === "run.start") return { id: "01JTESTRUN0000000000000003" } as never;
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, queryClient);

    await waitFor(() => {
      expect(screen.getByText("Required to start: guard-baseline-sha, branch-name")).toBeTruthy();
    });
    expect(screen.getByText("(optional)")).toBeTruthy();

    const startBtn = screen.getByRole("button", { name: "Start run" }) as HTMLButtonElement;
    expect(startBtn.disabled).toBe(true);

    fireEvent.change(screen.getByLabelText(/guard-baseline-sha/i), {
      target: { value: "  deadbeef  " },
    });
    expect(startBtn.disabled).toBe(true);

    fireEvent.change(screen.getByLabelText(/branch-name/i), {
      target: { value: "feat/repair" },
    });
    expect(startBtn.disabled).toBe(false);

    fireEvent.click(startBtn);
    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("run.start", {
        workflow: "yunta/merge-repair",
        request: null,
        ask_always: false,
        inputs: {
          "guard-baseline-sha": "deadbeef",
          "branch-name": "feat/repair",
        },
      });
    });
  });

  it("renders optional bool defaults in collapsible section for fragua-guided and submits overrides", async () => {
    const adminInit: InitializeResult = {
      protocol_version: 1,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);

    const guidedWorkflows: WorkflowSummaryView[] = [
      {
        name: "yunta/fragua-guided",
        place: { kind: "project" },
        description: "Guided change",
        node_count: 5,
      },
    ];
    const guidedPreflight: PreflightReport = {
      workflow: "yunta/fragua-guided",
      ok: true,
      base_sha: "abc123",
      project_initialized: true,
      errors: [],
      warnings: [],
      issues: [],
      inputs: [
        { name: "request", kind: { type: "text" }, required: true, is_request: true },
        {
          name: "consult",
          kind: { type: "bool" },
          required: false,
          default: "true",
          description: "Request a plan decision before editing",
        },
        {
          name: "proof",
          kind: { type: "bool" },
          required: false,
          default: "true",
          description: "Prepare a separate proof document",
        },
        {
          name: "second",
          kind: { type: "bool" },
          required: false,
          default: "true",
          description: "Request an additional review",
        },
      ],
    };

    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") return { items: guidedWorkflows } as never;
      if (method === "run.preflight") return guidedPreflight as never;
      if (method === "run.start") return { id: "01JTESTRUN0000000000000004" } as never;
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, queryClient);

    await waitFor(() => {
      expect(screen.getByText("Workflow inputs (3)")).toBeTruthy();
    });

    const consultBox = screen.getByLabelText(/consult/i) as HTMLInputElement;
    const proofBox = screen.getByLabelText(/proof/i) as HTMLInputElement;
    expect(consultBox.checked).toBe(true);
    expect(proofBox.checked).toBe(true);

    fireEvent.change(screen.getByLabelText(/^Request/), {
      target: { value: "Add readiness support" },
    });
    fireEvent.click(proofBox);
    expect(proofBox.checked).toBe(false);

    fireEvent.click(screen.getByRole("button", { name: "Start run" }));
    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("run.start", {
        workflow: "yunta/fragua-guided",
        request: "Add readiness support",
        ask_always: false,
        inputs: { proof: "false" },
      });
    });
  });

  it("validates typed int and enum inputs inline and blocks invalid submit", async () => {
    const adminInit: InitializeResult = {
      protocol_version: 1,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);

    const typedWorkflows: WorkflowSummaryView[] = [
      {
        name: "typed",
        place: { kind: "project" },
        description: "Typed inputs",
        node_count: 1,
      },
    ];
    const typedPreflight: PreflightReport = {
      workflow: "typed",
      ok: true,
      base_sha: "abc123",
      project_initialized: true,
      errors: [],
      warnings: [],
      issues: [],
      inputs: [
        { name: "retries", kind: { type: "int" }, required: true },
        { name: "mode", kind: { type: "enum" }, required: true, values: ["hold", "publish"] },
      ],
    };

    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") return { items: typedWorkflows } as never;
      if (method === "run.preflight") return typedPreflight as never;
      if (method === "run.start") return { id: "01JTESTRUN0000000000000005" } as never;
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, queryClient);

    await waitFor(() => {
      expect(screen.getByLabelText(/retries/i)).toBeTruthy();
    });

    const retriesInput = screen.getByLabelText(/retries/i) as HTMLInputElement;
    const modeSelect = screen.getByLabelText(/mode/i) as HTMLSelectElement;
    const startBtn = screen.getByRole("button", { name: "Start run" }) as HTMLButtonElement;

    fireEvent.change(retriesInput, { target: { value: "abc" } });
    expect(screen.getByText("Must be a 64-bit integer")).toBeTruthy();
    expect(startBtn.disabled).toBe(true);

    fireEvent.change(retriesInput, { target: { value: "3" } });
    expect(screen.queryByText("Must be a 64-bit integer")).toBeNull();
    expect(startBtn.disabled).toBe(true);

    fireEvent.change(modeSelect, { target: { value: "publish" } });
    expect(startBtn.disabled).toBe(false);

    fireEvent.click(startBtn);
    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("run.start", {
        workflow: "typed",
        request: null,
        ask_always: false,
        inputs: { retries: "3", mode: "publish" },
      });
    });
  });

  it("preserves request draft across workflow switches and reopen while isolating overrides per workflow and project", async () => {
    const adminInit: InitializeResult = {
      protocol_version: 1,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);

    const workflows: WorkflowSummaryView[] = [
      { name: "alpha", place: { kind: "project" }, description: "Alpha", node_count: 1 },
      { name: "beta", place: { kind: "project" }, description: "Beta", node_count: 1 },
    ];
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") return { items: workflows } as never;
      if (method === "run.preflight") {
        const p = params as { workflow: string };
        return {
          workflow: p.workflow,
          ok: true,
          base_sha: "abc123",
          project_initialized: true,
          errors: [],
          warnings: [],
          issues: [],
          inputs: [
            { name: "request", kind: { type: "text" }, required: true, is_request: true },
            { name: "target", kind: { type: "text" }, required: true },
          ],
        } as PreflightReport as never;
      }
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderWithRouter(
      <ActiveProjectProvider>
        <ProjectScopeHarness />
      </ActiveProjectProvider>,
      queryClient,
    );

    fireEvent.click(await screen.findByRole("button", { name: "Project A", hidden: true }));
    await waitFor(() => {
      expect(screen.getByText("Preflight checks passed for alpha.")).toBeTruthy();
    });

    fireEvent.change(screen.getByLabelText(/^Request/), {
      target: { value: "Shared draft text" },
    });
    fireEvent.change(screen.getByLabelText(/^target/), {
      target: { value: "alpha-proj-a" },
    });

    // Switch workflow: request preserved, custom override isolated.
    fireEvent.change(screen.getByLabelText("Workflow"), { target: { value: "beta" } });
    await waitFor(() => {
      expect(screen.getByText("Preflight checks passed for beta.")).toBeTruthy();
    });
    expect((screen.getByLabelText(/^Request/) as HTMLTextAreaElement).value).toBe(
      "Shared draft text",
    );
    expect((screen.getByLabelText(/^target/) as HTMLInputElement).value).toBe("");

    // Switch back to alpha: alpha's override is still intact.
    fireEvent.change(screen.getByLabelText("Workflow"), { target: { value: "alpha" } });
    await waitFor(() => {
      expect((screen.getByLabelText(/^target/) as HTMLInputElement).value).toBe("alpha-proj-a");
    });

    // Switch activeProject with the same workflow name: override isolated per project.
    fireEvent.click(screen.getByRole("button", { name: "Project B", hidden: true }));
    await waitFor(() => {
      expect((screen.getByLabelText(/^target/) as HTMLInputElement).value).toBe("");
    });

    // Close and reopen dialog: request draft preserved.
    fireEvent.click(screen.getByRole("button", { name: "Toggle Dialog", hidden: true }));
    fireEvent.click(screen.getByRole("button", { name: "Toggle Dialog", hidden: true }));
    await waitFor(() => {
      expect((screen.getByLabelText(/^Request/) as HTMLTextAreaElement).value).toBe(
        "Shared draft text",
      );
    });
  });

  it("renders input_invalid preflight issues without an Open Workflow Studio CTA", async () => {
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
      if (method === "workflow.list") return { items: WORKFLOWS } as never;
      if (method === "run.preflight") {
        return {
          workflow: "ship",
          ok: false,
          base_sha: "abc123",
          project_initialized: true,
          errors: ["[invalid_input] input `retries` expects an integer"],
          warnings: [],
          issues: [
            {
              kind: { code: "input_invalid", input: "retries", rule: "invalid_input" },
              message: "input `retries` expects an integer",
              fix: "provide a valid value for input `retries`",
            },
          ],
        } as PreflightReport as never;
      }
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, queryClient);

    await waitFor(() => {
      expect(screen.getByText("input invalid")).toBeTruthy();
      expect(screen.getByText("retries (invalid_input)")).toBeTruthy();
    });
    expect(screen.queryByRole("button", { name: "Open Workflow Studio" })).toBeNull();
  });

  it("renders gateway_unavailable preflight blocker with Open Providers action", async () => {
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
      if (method === "workflow.list") return { items: WORKFLOWS } as never;
      if (method === "run.preflight") {
        return {
          workflow: "ship",
          ok: false,
          base_sha: "abc123",
          project_initialized: true,
          errors: ["[gateway_unavailable] loopback gateway refused connection"],
          warnings: [],
          issues: [
            {
              kind: { code: "gateway_unavailable", provider: "claude", gateway: "corp" },
              message: "provider `claude` loopback gateway `corp` refused connection",
              fix: "start the local gateway listener at http://127.0.0.1:18787",
            },
          ],
        } as PreflightReport as never;
      }
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, queryClient);

    await waitFor(() => {
      expect(screen.getByText("gateway unavailable")).toBeTruthy();
      expect(screen.getByText("claude / corp")).toBeTruthy();
    });
    expect(screen.getByRole("button", { name: "Open Providers" })).toBeTruthy();
  });

  it("previews the exact repository and scope and sends the same workspace and project on launch", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue({
      role: "runner",
      actor_id: "alice",
      capabilities: ["web"],
      server_version: "0.1.0",
      protocol_version: 1,
    });
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "checkout", activeProject: "api" }),
    );
    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workspace.list")
        return {
          can_manage: false,
          items: [
            {
              id: "checkout",
              name: "Checkout",
              projects: ["api"],
              members: [{ subject: "alice", project: "api", access: "run" }],
            },
          ],
        } as never;
      if (method === "workspace.workflows") return { workspace: "checkout", items: [] } as never;
      if (method === "workflow.list") return { items: WORKFLOWS } as never;
      if (method === "run.preflight")
        return {
          ...GREEN_PREFLIGHT,
          target: {
            project_id: "api",
            workspace: "checkout",
            repository: "shop/api",
            repository_id: "test",
            writable_paths: ["src/**"],
            changed_paths: [],
            dynamic_scope: true,
          },
        } as never;
      if (method === "run.start") return { id: "01JTESTRUN0000000000000001" } as never;
      return {} as never;
    });
    renderWithRouter(
      <ActiveProjectProvider>
        <StartRunDialog open onOpenChange={vi.fn()} />
      </ActiveProjectProvider>,
      new QueryClient(),
    );
    expect(await screen.findByText("shop/api")).toBeTruthy();
    expect(screen.getByText(/src\/\*\*.*runtime paths/)).toBeTruthy();
    expect(call).toHaveBeenCalledWith("run.preflight", {
      workflow: "ship",
      project: "api",
      workspace: "checkout",
      mode: "readiness",
    });
    fireEvent.click(screen.getByRole("button", { name: "Start run" }));
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("run.start", {
        workflow: "ship",
        project: "api",
        workspace: "checkout",
        ask_always: false,
        request: null,
      }),
    );
  });
});
