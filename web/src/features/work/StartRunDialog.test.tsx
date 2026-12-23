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
import userEvent from "@testing-library/user-event";
import { type ReactNode, useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ActiveProjectProvider, useActiveProject } from "../../lib/project";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import {
  type DaemonStatusView,
  type ExecutionPlan,
  type InitializeResult,
  PREFLIGHT_REFUSAL_RULE,
  PROTOCOL_VERSION,
  type PreflightIssue,
  type PreflightReport,
  type ProjectInitView,
  type RunRequest,
  type RunView,
  type WorkflowInputView,
  type WorkflowSummaryView,
} from "../../protocol/generated";
import { queryKeys } from "../../protocol/queries";
import { SetupReturn } from "./SetupReturn";
import { StartRunDialog } from "./StartRunDialog";
import { StartDraftsProvider } from "./startRunForm";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  window.localStorage.clear();
});

function renderWithRouter(ui: ReactNode, queryClient: QueryClient) {
  const rootRoute = createRootRoute({ component: () => <>{ui}</> });
  const inboxRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/inbox",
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
      inboxRoute,
      settingsRoute,
      daemonRoute,
      providersRoute,
      runDetailRoute,
    ]),
    history: createMemoryHistory({ initialEntries: ["/inbox"] }),
  });

  return {
    router,
    ...render(
      <QueryClientProvider client={queryClient}>
        <StartDraftsProvider>
          <RouterProvider router={router} />
        </StartDraftsProvider>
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
  mode: "readiness",
  workflow: "ship",
  ok: false,
  base_sha: "abc123",
  project_initialized: false,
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
  mode: "readiness",
  workflow: "ship",
  ok: true,
  base_sha: "abc123",
  project_initialized: true,
  warnings: [],
  issues: [],
};

const ADMIN_INIT: InitializeResult = {
  protocol_version: PROTOCOL_VERSION,
  server_version: "0.1.0",
  capabilities: ["web"],
  role: "admin",
  actor_id: "alice",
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

/** Whether Start run is offered. It never leaves the Tab order: `aria-disabled` withholds it. */
function startOffered(): boolean {
  const button = screen.getByRole<HTMLButtonElement>("button", { name: /^(Start run|Starting…)$/ });
  expect(button.disabled, "Start run leaves the Tab order").toBe(false);
  return button.getAttribute("aria-disabled") !== "true";
}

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

function WorkspaceScopeHarness() {
  const { setActiveProject } = useActiveProject();
  return (
    <>
      <button type="button" onClick={() => setActiveProject("api", "checkout")}>
        Checkout API
      </button>
      <button type="button" onClick={() => setActiveProject("api", "billing")}>
        Billing API
      </button>
      <StartRunDialog open onOpenChange={vi.fn()} />
    </>
  );
}

const EXECUTION: ExecutionPlan = {
  steps: [
    { path: "prepare", runners: ["main"] },
    { path: "nested/build", runners: ["main"] },
    {
      path: "compare",
      runners: ["main", "restricted"],
      locked: "This step requires multiple reviewers.",
    },
  ],
  choices: [
    {
      name: "main",
      provider: "claude",
      provider_name: "Claude Code",
      model: "sonnet",
      effort: "high",
      fallback: ["backup"],
      warning: "Quota exhausted recently.",
    },
    { name: "backup", provider: "codex", provider_name: "Codex", fallback: [] },
    {
      name: "restricted",
      provider: "other",
      provider_name: "other",
      fallback: [],
      blocked: {
        code: "policy_provider_denied",
        message: "Unavailable by policy.",
        fix: "Pick another provider.",
      },
    },
  ],
  truncated: false,
};
function providerDialog(
  role: "admin" | "runner" = "admin",
  plan: (params: RunRequest) => ExecutionPlan | undefined = () => EXECUTION,
) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  client.setQueryData(queryKeys.initialize, { ...ADMIN_INIT, role });
  client.setQueryData(queryKeys.workflows, { items: WORKFLOWS });
  const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
    if (method === "daemon.status") return READY_STATUS as never;
    if (method === "run.preflight")
      return { ...GREEN_PREFLIGHT, execution: plan(params as RunRequest) } as never;
    if (method === "run.start") return { id: "01JTESTRUN0000000000000001" } as never;
    if (method === "provider.probe") throw new Error("Provider offline");
    return {} as never;
  });
  const view = renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, client);
  return { client, call, view };
}
describe("StartRunDialog", () => {
  it("checks and launches the exact selected steps without overriding locked reviewers or defaults", async () => {
    const { call } = providerDialog();
    const bulk = await screen.findByLabelText("Runner for this run");
    expect(screen.getByText("Quota exhausted recently.")).toBeTruthy();
    expect(screen.getByText(/Fallback → backup · codex · Automatic/)).toBeTruthy();
    expect(
      (within(bulk).getByRole("option", { name: /Unavailable by policy/ }) as HTMLOptionElement)
        .disabled,
    ).toBe(true);
    fireEvent.change(bulk, { target: { value: "backup" } });
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "run.preflight",
        expect.objectContaining({ runners: { prepare: "backup", "nested/build": "backup" } }),
      ),
    );
    fireEvent.click(screen.getByText(/Choose by step/));
    expect(screen.queryByLabelText("Runner for compare")).toBeNull();
    fireEvent.change(screen.getByLabelText("Runner for prepare"), { target: { value: "" } });
    const runnerMap = { "nested/build": "backup" };
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "run.preflight",
        expect.objectContaining({ runners: runnerMap }),
      ),
    );
    await waitFor(() => expect(startOffered()).toBe(true));
    fireEvent.click(screen.getByRole("button", { name: "Start run" }));
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "run.start",
        expect.objectContaining({ runners: runnerMap }),
      ),
    );
    expect(call).not.toHaveBeenCalledWith("config.save", expect.anything());
    expect(call).not.toHaveBeenCalledWith("provider.probe", expect.anything());
  });
  it("uses one selector for an implicit provider and offers setup when the workflow has no configured runner", async () => {
    providerDialog("admin", () => ({
      steps: [{ path: "write", runners: ["claude"] }],
      choices: [],
      truncated: false,
    }));
    const provider = await screen.findByLabelText("Runner for write");
    expect(provider.textContent).toContain("Workflow default");
    expect(screen.getByText("Workflow default · claude · Automatic")).toBeTruthy();
    expect(screen.getByText(/Configure runners to add another choice/)).toBeTruthy();
    expect(screen.queryByText(/Choose by step/)).toBeNull();
    expect(screen.queryByLabelText("Runner for this run")).toBeNull();
  });
  it("limits a partial plan to individual overrides and searches beyond the first page", async () => {
    const steps = Array.from({ length: 35 }, (_, i) => ({
      path: `nested/step-${i}`,
      runners: ["main"],
    }));
    const { call } = providerDialog("admin", () => ({ ...EXECUTION, steps, truncated: true }));
    fireEvent.click(await screen.findByText("Choose by step"));
    expect(screen.queryByLabelText("Runner for this run")).toBeNull();
    expect(screen.queryByLabelText("Runner for nested/step-33")).toBeNull();
    fireEvent.change(screen.getByLabelText("Find a step"), { target: { value: "step-33" } });
    fireEvent.change(screen.getByLabelText("Runner for nested/step-33"), {
      target: { value: "backup" },
    });
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "run.preflight",
        expect.objectContaining({ runners: { "nested/step-33": "backup" } }),
      ),
    );
  });
  it("requires a fresh confirmation before any token-spending provider test", async () => {
    const { call } = providerDialog();
    fireEvent.click(await screen.findByText("Check provider access"));
    fireEvent.click(screen.getByRole("button", { name: "Check claude setup" }));
    await screen.findByText("Provider offline");
    expect(call).toHaveBeenCalledWith("provider.probe", { provider: "claude" });
    fireEvent.click(screen.getByRole("button", { name: "Test with one turn" }));
    expect(screen.getByText(/may incur a charge/)).toBeTruthy();
    expect(call).not.toHaveBeenCalledWith(
      "provider.probe",
      expect.objectContaining({ turn: true }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Send one test turn" }));
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("provider.probe", { provider: "claude", turn: true }),
    );
    expect(screen.queryByRole("button", { name: "Send one test turn" })).toBeNull();
    expect(call).not.toHaveBeenCalledWith("run.start", expect.anything());
  });
  it("withholds launch when a runner disappears and recovers by dropping the run-only overrides", async () => {
    const { call } = providerDialog("runner", (request) =>
      request.runners ? undefined : EXECUTION,
    );
    const bulk = await screen.findByLabelText("Runner for this run");
    expect(screen.queryByText("Check provider access")).toBeNull();
    expect(screen.queryByText("Configure runners")).toBeNull();
    fireEvent.change(bulk, { target: { value: "backup" } });
    await screen.findByText(/A step or runner is no longer available/);
    expect(startOffered()).toBe(false);
    fireEvent.click(screen.getByRole("button", { name: "Reset choices" }));
    await waitFor(() => expect(startOffered()).toBe(true));
    const requests = call.mock.calls.filter(([m]) => m === "run.preflight");
    expect(requests.at(-1)?.[1]).not.toHaveProperty("runners");
  });
  it("keeps the request and run-only choices while the admin edits runner settings", async () => {
    const { call, client, view } = providerDialog();
    fireEvent.change(await screen.findByLabelText("Runner for this run"), {
      target: { value: "backup" },
    });
    fireEvent.change(screen.getByLabelText(/^Request/), { target: { value: "Check this build" } });
    fireEvent.click(screen.getByRole("button", { name: "Configure runners" }));
    await waitFor(() => expect(view.router.state.location.pathname).toBe("/settings/project"));
    expect(view.router.state.location.hash).toBe("runners");
    cleanup();
    renderWithRouter(<SetupReturn actor="alice" project={null} />, client);
    fireEvent.click(await screen.findByRole("button", { name: "Recheck and continue" }));
    expect(await screen.findByDisplayValue("Check this build")).toBeTruthy();
    const bulk = await screen.findByLabelText("Runner for this run");
    expect((bulk as HTMLSelectElement).value).toBe("backup");
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "run.preflight",
        expect.objectContaining({
          request: "Check this build",
          runners: { prepare: "backup", "nested/build": "backup" },
        }),
      ),
    );
  });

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
      protocol_version: PROTOCOL_VERSION,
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

    expect(startOffered()).toBe(false);

    fireEvent.click(screen.getByRole("button", { name: "Initialize project config" }));

    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("project.init", { dry_run: false });
    });
    await waitFor(() => {
      expect(startOffered()).toBe(true);
    });

    fireEvent.click(screen.getByRole("button", { name: "Start run" }));
    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("run.start", {
        workflow: "ship",
        request: null,
        ask_always: false,
        return_after_commit: true,
      });
    });
    expect(onOpenChange).toHaveBeenCalledWith(false);
  });

  it("shows read-only Admin guidance without calling project.init for non-Admin Runner sessions", async () => {
    const runnerInit: InitializeResult = {
      protocol_version: PROTOCOL_VERSION,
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

  it("renders a config_invalid location and the action of a start refused under its own rule", async () => {
    const adminInit: InitializeResult = {
      protocol_version: PROTOCOL_VERSION,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);

    let preflightResponse: PreflightReport = {
      mode: "readiness",
      workflow: "ship",
      ok: false,
      base_sha: "abc123",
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

    preflightResponse = GREEN_PREFLIGHT;
    await queryClient.refetchQueries({ queryKey: ["preflight"] });
    await waitFor(() => {
      expect(startOffered()).toBe(true);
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
      protocol_version: PROTOCOL_VERSION,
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
      expect(startOffered()).toBe(true);
    });
  });

  it("renders projectConfigQuery.error in an ErrorBanner when zero workflows exist", async () => {
    const adminInit: InitializeResult = {
      protocol_version: PROTOCOL_VERSION,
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

  it("marks the request a workflow needs and leaves judging it to the engine", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const fixWorkflow: WorkflowSummaryView[] = [
      { name: "yunta/fix", place: { kind: "project" }, description: "Fix a bug", node_count: 4 },
    ];
    const fixPreflight: PreflightReport = {
      ...GREEN_PREFLIGHT,
      workflow: "yunta/fix",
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
      return {} as never;
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, queryClient);

    await waitFor(() => {
      expect(screen.getByText("Status: ready for inputs")).toBeTruthy();
    });
    expect(callSpy).toHaveBeenCalledWith("run.preflight", {
      workflow: "yunta/fix",
      request: null,
      mode: "readiness",
    });
    const requestBox = screen.getByPlaceholderText("What needs to be fixed");
    expect(requestBox.getAttribute("aria-required")).toBe("true");
    expect(requestBox.getAttribute("aria-invalid")).toBe("false");
    expect(startOffered()).toBe(true);
  });

  it("lays out the inputs a person must fill in before the optional ones", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const mergeWorkflows: WorkflowSummaryView[] = [
      {
        name: "yunta/merge-repair",
        place: { kind: "project" },
        description: "Repair merge conflicts",
        node_count: 3,
      },
    ];
    const mergePreflight: PreflightReport = {
      ...GREEN_PREFLIGHT,
      workflow: "yunta/merge-repair",
      inputs: [
        { name: "guard-baseline-sha", kind: { type: "text" }, required: true },
        { name: "branch-name", kind: { type: "text" }, required: true },
        { name: "attempts", kind: { type: "int" }, required: true, default: "2" },
      ],
    };
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") return { items: mergeWorkflows } as never;
      if (method === "run.preflight") return mergePreflight as never;
      return {} as never;
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, queryClient);

    const optional = await screen.findByText("Workflow inputs (1)");
    expect(screen.getByText("(optional)")).toBeTruthy();
    const disclosure = optional.closest("details");
    for (const needed of ["guard-baseline-sha", "branch-name"]) {
      const field = screen.getByRole("textbox", { name: needed });
      expect(field.getAttribute("aria-required")).toBe("true");
      expect(disclosure?.contains(field)).toBe(false);
    }
    const attempts = screen.getByRole("textbox", { name: "attempts" }) as HTMLInputElement;
    expect(disclosure?.contains(attempts)).toBe(true);
    expect(attempts.value).toBe("2");
  });

  it("answers a boolean with one click on either value and sends only what changed", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const guidedWorkflows: WorkflowSummaryView[] = [
      {
        name: "yunta/fragua-guided",
        place: { kind: "project" },
        description: "Guided change",
        node_count: 5,
      },
    ];
    const guidedPreflight: PreflightReport = {
      ...GREEN_PREFLIGHT,
      workflow: "yunta/fragua-guided",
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
      ],
    };
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") return { items: guidedWorkflows } as never;
      if (method === "run.preflight") return guidedPreflight as never;
      if (method === "run.start") return { id: "01JTESTRUN0000000000000004" } as never;
      return {} as never;
    });

    const user = userEvent.setup();
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, queryClient);

    await user.click(await screen.findByText("Workflow inputs (2)"));
    const consult = screen.getByRole("radiogroup", { name: "consult" });
    const proof = screen.getByRole("radiogroup", { name: "proof" });
    expect(proof.getAttribute("aria-describedby")).toBe("start-input-proof-description");
    expect((within(consult).getByRole("radio", { name: "true" }) as HTMLInputElement).checked).toBe(
      true,
    );
    await user.click(within(proof).getByRole("radio", { name: "false" }));
    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("run.preflight", {
        workflow: "yunta/fragua-guided",
        request: null,
        inputs: { proof: "false" },
        mode: "readiness",
      });
    });

    await user.type(screen.getByRole("textbox", { name: /^Request/ }), "Add readiness support");
    await user.tab();
    await waitFor(() => {
      expect(startOffered()).toBe(true);
    });
    await user.click(screen.getByRole("button", { name: "Start run" }));
    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("run.start", {
        workflow: "yunta/fragua-guided",
        request: "Add readiness support",
        ask_always: false,
        inputs: { proof: "false" },
        return_after_commit: true,
      });
    });
  });

  it("keeps each project's request and inputs apart while the app runs", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const workflows: WorkflowSummaryView[] = [
      { name: "alpha", place: { kind: "project" }, description: "Alpha", node_count: 1 },
    ];
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") return { items: workflows } as never;
      if (method === "run.preflight") {
        const p = params as { workflow: string };
        return {
          ...GREEN_PREFLIGHT,
          workflow: p.workflow,
          inputs: [
            { name: "request", kind: { type: "text" }, required: true, is_request: true },
            { name: "target", kind: { type: "text" }, required: true },
          ],
        } satisfies PreflightReport as never;
      }
      return {} as never;
    });

    const user = userEvent.setup();
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderWithRouter(
      <ActiveProjectProvider>
        <ProjectScopeHarness />
      </ActiveProjectProvider>,
      queryClient,
    );

    fireEvent.click(await screen.findByRole("button", { name: "Project A", hidden: true }));
    const target = await screen.findByRole("textbox", { name: "target" });
    await user.type(screen.getByRole("textbox", { name: /^Request/ }), "Draft for A");
    await user.type(target, "alpha-a");
    await user.tab();
    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("run.preflight", {
        workflow: "alpha",
        request: "Draft for A",
        inputs: { target: "alpha-a" },
        project: "proj-a",
        mode: "readiness",
      });
    });

    fireEvent.click(screen.getByRole("button", { name: "Project B", hidden: true }));
    await waitFor(() => {
      expect((screen.getByRole("textbox", { name: /^Request/ }) as HTMLTextAreaElement).value).toBe(
        "",
      );
    });
    expect(
      ((await screen.findByRole("textbox", { name: "target" })) as HTMLInputElement).value,
    ).toBe("");

    fireEvent.click(screen.getByRole("button", { name: "Project A", hidden: true }));
    fireEvent.click(screen.getByRole("button", { name: "Toggle Dialog", hidden: true }));
    fireEvent.click(screen.getByRole("button", { name: "Toggle Dialog", hidden: true }));
    await waitFor(() => {
      expect((screen.getByRole("textbox", { name: /^Request/ }) as HTMLTextAreaElement).value).toBe(
        "Draft for A",
      );
    });
    expect(
      ((await screen.findByRole("textbox", { name: "target" })) as HTMLInputElement).value,
    ).toBe("alpha-a");
  });

  it("renders gateway_unavailable preflight blocker with Open Providers action", async () => {
    const adminInit: InitializeResult = {
      protocol_version: PROTOCOL_VERSION,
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
          mode: "readiness",
          workflow: "ship",
          ok: false,
          base_sha: "abc123",
          project_initialized: true,
          warnings: [],
          issues: [
            {
              kind: { code: "gateway_unavailable", provider: "claude-corp" },
              message: "the loopback gateway of provider `claude-corp` refused connection",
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
      expect(screen.getByText("claude-corp")).toBeTruthy();
    });
    fireEvent.change(screen.getByLabelText(/^Request/), {
      target: { value: "Do not lose the shipping request" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Open Providers" }));
    cleanup();
    renderWithRouter(<SetupReturn actor="bob" project={null} />, queryClient);
    expect(screen.queryByRole("button", { name: "Recheck and continue" })).toBeNull();
    cleanup();
    renderWithRouter(
      <SetupReturn actor="alice" project={null} workspace="unrelated" />,
      queryClient,
    );
    expect(screen.queryByRole("button", { name: "Recheck and continue" })).toBeNull();
    cleanup();
    renderWithRouter(<SetupReturn actor="alice" project={null} />, queryClient);
    fireEvent.click(await screen.findByRole("button", { name: "Recheck and continue" }));
    expect(await screen.findByDisplayValue("Do not lose the shipping request")).toBeTruthy();
    expect(await screen.findByText("gateway unavailable")).toBeTruthy();
    expect(
      vi.mocked(yuntaClient.call).mock.calls.filter(([m]) => m === "run.preflight"),
    ).toHaveLength(2);
  });

  it.each([false, true])(
    "uses the original workspace for a correction and the selected one for a new run (correction %s)",
    async (correcting) => {
      const correction = {
        id: "stopped",
        workflow: "ship",
        project: "api",
        target: { workspace: "checkout", project_id: "api", work_item: "original" },
      } as RunView;
      vi.spyOn(yuntaClient, "initialize").mockResolvedValue({
        role: "runner",
        actor_id: "alice",
        capabilities: ["web"],
        server_version: "0.1.0",
        protocol_version: PROTOCOL_VERSION,
      });
      window.localStorage.setItem(
        "yunta.web.workspaceProject",
        JSON.stringify({
          activeWorkspace: correcting ? "unrelated" : "checkout",
          activeProject: correcting ? "docs" : "api",
        }),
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
          <StartRunDialog open onOpenChange={vi.fn()} {...(correcting ? { correction } : {})} />
        </ActiveProjectProvider>,
        new QueryClient({ defaultOptions: { queries: { retry: false } } }),
      );
      expect(await screen.findByText("shop/api")).toBeTruthy();
      expect(screen.getByText(/src\/\*\*.*runtime paths/)).toBeTruthy();
      expect(call).toHaveBeenCalledWith("run.preflight", {
        workflow: "ship",
        request: null,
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
          ...(correcting ? { corrects: "stopped", idempotency_key: expect.any(String) } : {}),
          ask_always: false,
          request: null,
          return_after_commit: true,
        }),
      );
    },
  );

  it("blocks launch when the preflight target mismatches the active workspace or project", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue({
      ...ADMIN_INIT,
      role: "runner",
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
            workspace: "other-ws",
            repository: "other/api",
            repository_id: "test",
            writable_paths: ["src/**"],
            changed_paths: [],
            dynamic_scope: false,
          },
        } as never;
      return {} as never;
    });

    renderWithRouter(
      <ActiveProjectProvider>
        <StartRunDialog open onOpenChange={vi.fn()} />
      </ActiveProjectProvider>,
      new QueryClient({ defaultOptions: { queries: { retry: false } } }),
    );

    expect(
      await screen.findByText(
        "The preview does not match the selected workspace, project or repository. Choose the target again.",
      ),
    ).toBeTruthy();
    expect(startOffered()).toBe(false);
    fireEvent.click(screen.getByRole("button", { name: "Start run" }));
    expect(call).not.toHaveBeenCalledWith("run.start", expect.anything());
  });

  it("isolates drafts and in-flight starts across workspaces sharing a project id", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    let resolveCheckoutStart!: (value: unknown) => void;
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workspace.list")
        return {
          can_manage: true,
          items: [
            {
              id: "checkout",
              name: "Checkout",
              projects: ["api"],
              project_access: { api: "run" },
            },
            {
              id: "billing",
              name: "Billing",
              projects: ["api"],
              project_access: { api: "run" },
            },
          ],
        } as never;
      if (method === "workflow.list") return { items: WORKFLOWS } as never;
      if (method === "run.preflight") {
        const p = params as { workspace?: string; project?: string };
        return {
          ...shipReport([]),
          target: {
            project_id: p.project ?? "api",
            workspace: p.workspace ?? null,
            repository: `${p.workspace ?? "root"}/api`,
            repository_id: "test",
            writable_paths: ["src/**"],
            changed_paths: [],
            dynamic_scope: false,
          },
        } as never;
      }
      if (method === "run.start") {
        return new Promise((resolve) => {
          resolveCheckoutStart = resolve;
        }) as never;
      }
      return {} as never;
    });

    const user = userEvent.setup();
    renderWithRouter(
      <ActiveProjectProvider>
        <WorkspaceScopeHarness />
      </ActiveProjectProvider>,
      new QueryClient({ defaultOptions: { queries: { retry: false } } }),
    );

    fireEvent.click(await screen.findByRole("button", { name: "Checkout API", hidden: true }));
    expect(await screen.findByText("checkout/api")).toBeTruthy();
    await user.type(screen.getByRole("textbox", { name: /^Request/ }), "Checkout draft");
    await user.type(screen.getByRole("textbox", { name: "target" }), "cart");
    await user.tab();
    await waitFor(() => expect(startOffered()).toBe(true));

    await user.click(screen.getByRole("button", { name: "Start run" }));
    await waitFor(() =>
      expect(callSpy).toHaveBeenCalledWith(
        "run.start",
        expect.objectContaining({ workspace: "checkout", project: "api" }),
      ),
    );

    fireEvent.click(screen.getByRole("button", { name: "Billing API", hidden: true }));
    expect(await screen.findByText("billing/api")).toBeTruthy();
    const billingRequest = screen.getByRole("textbox", { name: /^Request/ }) as HTMLTextAreaElement;
    const billingTarget = screen.getByRole("textbox", { name: "target" }) as HTMLInputElement;
    expect(billingRequest.value).toBe("");
    expect(billingTarget.value).toBe("");
    expect(billingRequest.disabled).toBe(false);
    expect(startOffered()).toBe(true);

    await user.type(billingRequest, "Uncommitted billing secret");
    fireEvent.click(screen.getByRole("button", { name: "Checkout API", hidden: true }));
    await waitFor(() => {
      expect(screen.queryByDisplayValue("Uncommitted billing secret")).toBeNull();
      expect((screen.getByRole("textbox", { name: /^Request/ }) as HTMLTextAreaElement).value).toBe(
        "Checkout draft",
      );
    });
    resolveCheckoutStart({ id: "01JTESTRUN0000000000000010" });
    await waitFor(() =>
      expect((screen.getByRole("textbox", { name: /^Request/ }) as HTMLTextAreaElement).value).toBe(
        "",
      ),
    );
  });

  it("hides stale drafts and blocks launch when workspace run access drops or the actor changes", async () => {
    let currentActor = "alice";
    let checkoutAccess: "run" | "read" = "run";
    vi.spyOn(yuntaClient, "initialize").mockImplementation(async () => ({
      ...ADMIN_INIT,
      role: "runner",
      actor_id: currentActor,
    }));
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workspace.list")
        return {
          can_manage: false,
          items: [
            {
              id: "checkout",
              name: "Checkout",
              projects: ["api"],
              project_access: { api: checkoutAccess },
            },
          ],
        } as never;
      if (method === "workflow.list") return { items: WORKFLOWS } as never;
      if (method === "run.preflight")
        return {
          ...shipReport([]),
          target: {
            project_id: "api",
            workspace: "checkout",
            repository: "checkout/api",
            repository_id: "test",
            writable_paths: ["src/**"],
            changed_paths: [],
            dynamic_scope: false,
          },
        } as never;
      return {} as never;
    });

    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "checkout", activeProject: "api" }),
    );
    const user = userEvent.setup();
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderWithRouter(
      <ActiveProjectProvider>
        <StartRunDialog open onOpenChange={vi.fn()} />
      </ActiveProjectProvider>,
      queryClient,
    );

    expect(await screen.findByText("checkout/api")).toBeTruthy();
    await user.type(screen.getByRole("textbox", { name: /^Request/ }), "Sensitive alice draft");
    await user.tab();
    await waitFor(() => expect(startOffered()).toBe(true));

    checkoutAccess = "read";
    await queryClient.refetchQueries({ queryKey: ["workspaces"] });
    await waitFor(() => {
      expect(screen.getByRole("alert").textContent).toContain(
        "Run access is unavailable for the selected workspace and project.",
      );
    });
    expect(screen.queryByDisplayValue("Sensitive alice draft")).toBeNull();
    expect(screen.queryByText("checkout/api")).toBeNull();
    expect(startOffered()).toBe(false);
    fireEvent.click(screen.getByRole("button", { name: "Start run" }));
    expect(callSpy).not.toHaveBeenCalledWith("run.start", expect.anything());

    currentActor = "bob";
    checkoutAccess = "run";
    await queryClient.refetchQueries({ queryKey: ["initialize"] });
    await queryClient.refetchQueries({ queryKey: ["workspaces"] });
    expect(await screen.findByText("checkout/api")).toBeTruthy();
    expect((screen.getByRole("textbox", { name: /^Request/ }) as HTMLTextAreaElement).value).toBe(
      "",
    );
  });

  it("keeps a withheld Start run in the Tab order and announces each reason it gives", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") return { items: WORKFLOWS } as never;
      if (method === "run.preflight") {
        const held = (params as { inputs?: Record<string, string> }).inputs ?? {};
        return shipReport(held.target ? [] : [POLICY_DENIED]) as never;
      }
      return {} as never;
    });

    const user = userEvent.setup();
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, queryClient);

    await screen.findByText("Status: blocked");
    const start = screen.getByRole("button", { name: "Start run" });
    for (let presses = 0; presses < 20 && document.activeElement !== start; presses += 1) {
      await user.tab();
    }
    expect(document.activeElement, "Tab reaches a withheld Start run").toBe(start);
    expect(start.getAttribute("aria-disabled")).toBe("true");
    expect(
      screen.getByRole("button", {
        name: "Start run",
        description: "View issue · policy denied",
      }),
    ).toBe(start);
    const link = screen.getByRole("button", { name: "View issue · policy denied" });
    const reason = document.getElementById(
      start.getAttribute("aria-describedby") ?? "",
    ) as HTMLElement;
    expect(reason.getAttribute("role"), "the reason is a polite live region").toBe("status");

    await user.keyboard("{Enter}");
    expect(screen.getByRole("dialog", { name: "Start a run" })).toBeTruthy();
    expect(callSpy).not.toHaveBeenCalledWith("run.start", expect.anything());

    await user.click(link);
    expect(document.activeElement).toBe(screen.getByRole("alert", { name: "Preflight checks" }));
    await user.type(screen.getByRole("textbox", { name: "target" }), "docs");
    expect(reason.textContent).toBe("Leave the field to check what it holds.");
    await user.tab();
    await waitFor(() => expect(startOffered()).toBe(true));
    expect(reason.isConnected, "the live region stays mounted while its reason changes").toBe(true);
    expect(reason.textContent).toBe("");
    expect(start.hasAttribute("aria-describedby")).toBe(false);
  });

  it("keeps the focus on Start run when a refused start names no field", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") return { items: WORKFLOWS } as never;
      if (method === "run.preflight") return shipReport([]) as never;
      if (method === "run.start") throw refusal([POLICY_DENIED]);
      return {} as never;
    });

    const user = userEvent.setup();
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderWithRouter(<StartRunDialog open onOpenChange={vi.fn()} />, queryClient);

    await screen.findByText("Status: ready for inputs");
    const start = screen.getByRole("button", { name: "Start run" });
    await user.click(start);

    await screen.findByText("Status: blocked");
    expect(screen.getByRole("alert", { name: "Preflight checks" }).textContent).toContain(
      POLICY_DENIED.message,
    );
    expect(document.activeElement, "the focus stays where the person pressed").toBe(start);
    expect(
      screen.getByRole("button", {
        name: "Start run",
        description: "View issue · policy denied",
      }),
    ).toBe(start);
  });

  it("keeps an edit not yet committed when Escape closes the form, and asks with it on open", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "workflow.list") return { items: WORKFLOWS } as never;
      if (method === "run.preflight") return shipReport([]) as never;
      return {} as never;
    });
    const asked = () => callSpy.mock.calls.filter(([method]) => method === "run.preflight");

    const user = userEvent.setup();
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderWithRouter(<PageHost />, queryClient);

    await user.click(await screen.findByRole("button", { name: "Open the start form" }));
    await screen.findByText("Status: ready for inputs");
    await user.type(screen.getByRole("textbox", { name: "target" }), "  T-9 ");
    await user.type(screen.getByRole("textbox", { name: /^Request/ }), "Ship it");
    const before = asked().length;

    await user.keyboard("{Escape}");
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(asked().length, "a form that is closing asks nothing").toBe(before);

    await user.click(screen.getByRole("button", { name: "Open the start form" }));
    await screen.findByText("Status: ready for inputs");
    expect((screen.getByRole("textbox", { name: /^Request/ }) as HTMLTextAreaElement).value).toBe(
      "Ship it",
    );
    expect((screen.getByRole("textbox", { name: "target" }) as HTMLInputElement).value).toBe("T-9");
    expect(asked().slice(before)).toEqual([
      [
        "run.preflight",
        { workflow: "ship", request: "Ship it", inputs: { target: "T-9" }, mode: "readiness" },
      ],
    ]);
  });

  it("holds a form opened from another page still while a start is in flight", async () => {
    const pages = await startOnTheFirstPage();
    const before = pages.asked();

    fireEvent.click(pages.second);
    await waitFor(() => expect(document.querySelectorAll('[role="dialog"]')).toHaveLength(2));
    const form = heldForm();
    fireEvent.change(form.list, { target: { value: "tidy" } });
    await pages.user.click(form.pause);
    expect(form.pause.checked).toBe(false);
    expect(pages.asked(), "a form that opens during a start asks nothing").toBe(before);

    pages.answer.refuse(refusal([TARGET_MISSING]));
    await waitFor(() => expect(form.dialog.getByText(TARGET_MISSING.message)).toBeTruthy());
    expect(form.list.value).toBe("ship");
    expect(form.target.disabled).toBe(false);
    expect(pages.asked(), "the refusal is the report, with no check after it").toBe(before);
  });

  it("makes a refusal the report of a form opened again after its page was left", async () => {
    const pages = await startOnTheFirstPage();
    const before = pages.asked();

    fireEvent.click(pages.leave);
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    fireEvent.click(pages.second);
    const form = heldForm();
    expect(pages.asked(), "a form that opens during a start asks nothing").toBe(before);

    pages.answer.refuse(refusal([TARGET_MISSING]));
    await waitFor(() => expect(form.dialog.getByText(TARGET_MISSING.message)).toBeTruthy());
    expect(form.target.disabled).toBe(false);
    expect(pages.asked()).toBe(before);
  });

  it("clears the draft of a run that started after its page was left", async () => {
    const pages = await startOnTheFirstPage();

    fireEvent.click(pages.leave);
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    fireEvent.click(pages.second);
    const form = heldForm();
    expect(form.target.value).toBe("T-1");

    pages.answer.start({ id: "01JTESTRUN0000000000000009" });
    await waitFor(() => expect(form.target.value).toBe(""));
    expect(
      (form.dialog.getByRole("textbox", { name: /^Request/ }) as HTMLTextAreaElement).value,
    ).toBe("");
    expect(form.target.disabled).toBe(false);
  });
});

/**
 * Two pages that open the start form, the first of which the person can leave, and a start of
 * `ship` with `target` held sent from the first and still in flight.
 */
async function startOnTheFirstPage() {
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
  const answer = { start: (_run: unknown) => {}, refuse: (_error: unknown) => {} };
  const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
    if (method === "daemon.status") return READY_STATUS as never;
    if (method === "workflow.list") return { items: TWO_WORKFLOWS } as never;
    if (method === "run.preflight") return shipReport([]) as never;
    if (method === "run.start") {
      return new Promise((resolve, reject) => {
        answer.start = resolve;
        answer.refuse = reject;
      }) as never;
    }
    return {} as never;
  });
  const user = userEvent.setup();
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  renderWithRouter(
    <>
      <LeavablePage />
      <PageHost />
    </>,
    queryClient,
  );
  const opens = await screen.findAllByRole("button", { name: "Open the start form" });
  expect(opens).toHaveLength(2);
  const [first, second] = opens as [HTMLElement, HTMLElement];
  const leave = screen.getByRole("button", { name: "Leave the page" });

  await user.click(first);
  await screen.findByText("Status: ready for inputs");
  await user.type(screen.getByRole("textbox", { name: "target" }), "T-1");
  await user.tab();
  await waitFor(() => expect(startOffered()).toBe(true));
  await user.click(screen.getByRole("button", { name: "Start run" }));
  await waitFor(() =>
    expect(callSpy).toHaveBeenCalledWith(
      "run.start",
      expect.objectContaining({ workflow: "ship" }),
    ),
  );
  return {
    user,
    answer,
    second,
    leave,
    asked: () => callSpy.mock.calls.filter(([method]) => method === "run.preflight").length,
  };
}

/** The newest start form, which a start in flight holds still, read as a screen reader reads it. */
function heldForm() {
  const dialog = within(screen.getByRole("dialog", { name: "Start a run" }));
  // Two open forms give their fields the same ids, so a label may name the other form's field.
  const target = dialog.getByPlaceholderText("Enter target…") as HTMLInputElement;
  const list = dialog.getByDisplayValue("ship — Ship changes") as HTMLSelectElement;
  const pause = dialog.getByRole("checkbox", {
    name: "Pause at every human gate",
  }) as HTMLInputElement;
  expect(target.disabled).toBe(true);
  expect(list.disabled).toBe(true);
  expect(pause.disabled).toBe(true);
  expect(
    dialog.getByRole("button", {
      name: "Starting…",
      description:
        "Starting the run; the form holds still until the run exists or the daemon refuses it.",
    }),
  ).toBeTruthy();
  return { dialog, target, list, pause };
}

/** A page the person can leave, which unmounts the start form it opened. */
function LeavablePage() {
  const [here, setHere] = useState(true);
  return (
    <>
      <button type="button" onClick={() => setHere(false)}>
        Leave the page
      </button>
      {here ? <PageHost /> : null}
    </>
  );
}

/** A page that mounts the start form only while it is open, as Today, Work and the palette do. */
function PageHost() {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button type="button" onClick={() => setOpen(true)}>
        Open the start form
      </button>
      {open ? <StartRunDialog open onOpenChange={setOpen} /> : null}
    </>
  );
}

const TWO_WORKFLOWS: WorkflowSummaryView[] = [
  ...WORKFLOWS,
  { name: "tidy", place: { kind: "project" }, description: "Tidy one area", node_count: 1 },
];

const SHIP_INPUTS: WorkflowInputView[] = [
  { name: "target", kind: { type: "text" }, required: true },
];

const POLICY_DENIED: PreflightIssue = {
  kind: { code: "policy_denied", rule: "policy_provider_denied" },
  message: "provider `claude` is not allowed by organization policy (allowed: codex)",
  fix: "use a provider the organization policy allows",
};

const TARGET_MISSING: PreflightIssue = {
  kind: { code: "input_missing", input: "target" },
  message: "workflow requires input `target`",
  fix: "supply input `target` before starting the run",
};

function shipReport(issues: PreflightIssue[], mode: PreflightReport["mode"] = "readiness") {
  return {
    ...GREEN_PREFLIGHT,
    mode,
    ok: issues.length === 0,
    issues,
    inputs: SHIP_INPUTS,
  } satisfies PreflightReport;
}

/** The daemon's refusal of a start: its launch report as data. */
function refusal(issues: PreflightIssue[]): YuntaRpcError {
  return new YuntaRpcError({
    code: "refused",
    rule: PREFLIGHT_REFUSAL_RULE,
    fix: issues[0]?.fix ?? "",
    data: shipReport(issues, "launch"),
  });
}
