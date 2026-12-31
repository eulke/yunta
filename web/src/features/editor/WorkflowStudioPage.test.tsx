// @vitest-environment jsdom
import { notifyManager, QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import {
  type DomainWasmEngine,
  setDomainWasmEngineForTest,
  type WasmWorkflowCheckResult,
} from "../../lib/domainWasm";
import { ActiveProjectProvider } from "../../lib/project";
import { ThemeProvider } from "../../lib/theme";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type {
  Config,
  DaemonStatusView,
  InitializeResult,
  WorkflowUsageView,
} from "../../protocol/generated";
import { PROTOCOL_VERSION } from "../../protocol/generated";
import * as studioLayout from "./studioLayout";
import { type EditorSearchParams, WorkflowStudioPage } from "./WorkflowStudioPage";

if (typeof globalThis.ResizeObserver === "undefined") {
  (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  };
}

// Run TanStack Query observer notifications on the microtask queue so `act` flushes them deterministically.
beforeAll(() => {
  notifyManager.setScheduler(queueMicrotask);
});

afterAll(() => {
  notifyManager.setScheduler((cb) => {
    setTimeout(cb, 0);
  });
});

afterEach(() => {
  cleanup();
  window.localStorage.removeItem("yunta.web.workspaceProject");
  window.localStorage.removeItem("yunta.web.activeProject");
  setDomainWasmEngineForTest(null);
  vi.restoreAllMocks();
});

const ADMIN_INIT: InitializeResult = {
  protocol_version: PROTOCOL_VERSION,
  server_version: "0.1.0",
  capabilities: ["web"],
  role: "admin",
  actor_id: "alice",
};

const NEVER_RAN: WorkflowUsageView = { runs: [], steps: [] };

const READY_STATUS: DaemonStatusView = {
  version: "0.1.0",
  uptime_secs: 10,
  sandbox_backend: "seatbelt",
  live_runs: 0,
  waiting_runs: 0,
  socket_path: "/tmp/yunta.sock",
};

const SAMPLE_CONFIG = {
  project_base: "main",
  commands: { test: { cmd: "cargo test" } },
  agent_profiles: { builder: { provider: "claude" } },
  workspace: {
    branch_template: `yunta/${"$"}{workflow.name}/${"$"}{run.short_id}`,
    edit_branch_template: `yunta/${"$"}{workflow.name}/${"$"}{run.short_id}`,
    worktree_template: `${"$"}{project.slug}/${"$"}{run.short_id}`,
  },
  limits: {},
} as unknown as Config;

function renderStudio(
  workflowName: string,
  search: EditorSearchParams,
  queryClient: QueryClient,
  activeProject?: string | null,
) {
  if (activeProject) {
    window.localStorage.setItem("yunta.web.activeProject", activeProject);
  } else {
    window.localStorage.removeItem("yunta.web.activeProject");
  }
  const rootRoute = createRootRoute({});
  const editorRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/editor",
    component: () => <div>Workflows list</div>,
  });
  const studioRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/editor/$workflow",
    validateSearch: (raw: Record<string, unknown>): EditorSearchParams => ({
      ...(typeof raw.place === "string" ? { place: raw.place } : {}),
      ...(typeof raw.run === "string" ? { run: raw.run } : {}),
    }),
    component: function StudioRouteComponent() {
      const { workflow } = studioRoute.useParams();
      const routeSearch = studioRoute.useSearch();
      return <WorkflowStudioPage key={workflow} workflowName={workflow} search={routeSearch} />;
    },
  });
  const searchStr = new URLSearchParams(
    Object.entries(search).filter(([, v]) => typeof v === "string") as Array<[string, string]>,
  ).toString();
  const initialEntry = `/editor/${encodeURIComponent(workflowName)}${searchStr ? `?${searchStr}` : ""}`;
  const router = createRouter({
    routeTree: rootRoute.addChildren([editorRoute, studioRoute]),
    history: createMemoryHistory({ initialEntries: [initialEntry] }),
  });

  return {
    ...render(
      <ThemeProvider>
        <ActiveProjectProvider>
          <QueryClientProvider client={queryClient}>
            <RouterProvider router={router} />
          </QueryClientProvider>
        </ActiveProjectProvider>
      </ThemeProvider>,
    ),
    router,
  };
}

function makeFakeEngine(onCheck?: (yaml: string, cfg?: Config | null) => WasmWorkflowCheckResult) {
  const engine: DomainWasmEngine = {
    parseAndCheckWorkflow(yaml, cfg) {
      if (onCheck) {
        return onCheck(yaml, cfg);
      }
      return {
        ok: true,
        diagnostics: [],
        graph: {
          description: "Test",
          nodes: [
            {
              id: "plan",
              kind: "gate",
              standby: false,
              invariant: false,
              start_line: 6,
              end_line: 11,
              after: [],
              reads: [],
              writes: [],
              options: [{ id: "approve", label: "Approve" }],
              on_failure: [],
            },
          ],
          edges: [],
        },
      };
    },
    applyWorkflowEdit(yaml, edit) {
      const op = Array.isArray(edit) ? edit[0] : edit;
      if (op && op.op === "add_node") {
        return {
          ok: true,
          source: `${yaml}\n  ${op.id}:\n    kind: ${op.kind}\n`,
        };
      }
      return { ok: true, source: yaml };
    },
    previewWorkspaceNaming() {
      return { ok: true };
    },
  };
  return engine;
}

describe("WorkflowStudioPage", () => {
  it("preserves newly saved workflow YAML without resetting to template and passes effective config for known-names", async () => {
    const observedConfigs: Array<Config | null | undefined> = [];
    setDomainWasmEngineForTest(
      makeFakeEngine((yaml, cfg) => {
        observedConfigs.push(cfg);
        const hasUnknown = yaml.includes("unknown-cmd");
        return {
          ok: !hasUnknown,
          diagnostics: hasUnknown
            ? [
                {
                  rule: "known-names",
                  node: "check",
                  start_line: 8,
                  start_col: 5,
                  message: "unknown command `unknown-cmd`",
                  fix: "declare command in config.yaml",
                },
              ]
            : [],
          graph: {
            description: "Custom",
            nodes: [
              {
                id: "plan",
                kind: "gate",
                standby: false,
                invariant: false,
                start_line: 6,
                end_line: 11,
                after: [],
                reads: [],
                writes: [],
                options: [{ id: "approve", label: "Approve" }],
                on_failure: [],
              },
            ],
            edges: [],
          },
        };
      }),
    );

    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const savedSources: string[] = [];
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        if (savedSources.length === 0) {
          throw new YuntaRpcError({ code: "not_found", problem: "workflow not found" });
        }
        return {
          name: "brand-new",
          place: { kind: "project" },
          revision: "rev-saved-001",
          source: savedSources.at(-1) ?? "",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        const p = params as { source: string; place: { kind: string } };
        savedSources.push(p.source);
        return {
          name: "brand-new",
          place: p.place,
          revision: "rev-saved-001",
        } as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("brand-new", {}, qc);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /add node/i })).toBeTruthy();
    });

    // Insert a custom node so YAML diverges from NEW_WORKFLOW_TEMPLATE.
    fireEvent.click(screen.getByRole("button", { name: /add node/i }));
    fireEvent.change(screen.getByLabelText("New node id"), { target: { value: "verify-step" } });
    fireEvent.click(screen.getByRole("button", { name: /insert agent node/i }));

    // Save the brand-new workflow.
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    await waitFor(() => {
      expect(screen.getByText(/saved brand-new/i)).toBeTruthy();
    });
    expect(savedSources[0]).toContain("verify-step:");
    expect(callSpy).toHaveBeenCalledWith(
      "workflow.save",
      expect.objectContaining({
        name: "brand-new",
        expected: { kind: "absent" },
      }),
    );

    // Confirm cached query data holds saved YAML and was NOT wiped back to template.
    const cached = qc.getQueryData<{ source: string }>([
      "workflowSource",
      "brand-new",
      { kind: "project" },
    ]);
    expect(cached?.source).toContain("verify-step:");
    expect(observedConfigs.some((c) => c === SAMPLE_CONFIG)).toBe(true);
  });

  it("threads ?place=person into workflow.get, surfaces known-names issues, and keeps YAML editor mounted across tabs", async () => {
    setDomainWasmEngineForTest(
      makeFakeEngine((yaml) => ({
        ok: false,
        diagnostics: yaml.includes("missing-profile")
          ? [
              {
                rule: "known-names",
                node: "plan",
                start_line: 6,
                start_col: 1,
                message: "agent profile `missing-profile` is not configured",
                fix: "add an agent profile to config.yaml",
              },
            ]
          : [],
        graph: {
          description: "Personal",
          nodes: [
            {
              id: "plan",
              kind: "gate",
              standby: false,
              invariant: false,
              start_line: 6,
              end_line: 10,
              after: [],
              reads: [],
              writes: [],
              options: [{ id: "ok", label: "Approve" }],
              on_failure: [],
            },
          ],
          edges: [],
        },
      })),
    );

    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        return {
          name: "fragua",
          place: { kind: "person" },
          revision: "rev-person-1",
          source: "version: 1\nnodes:\n  plan:\n    role: missing-profile\n",
          gates: {},
          inputs: [],
        } as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", { place: "person" }, qc);

    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("workflow.get", {
        name: "fragua",
        place: { kind: "person" },
      });
    });

    // `known-names` issue must be shown (not hidden!).
    await waitFor(() => {
      expect(screen.getByRole("button", { name: /1 issue/i })).toBeTruthy();
    });

    expect((screen.getByRole("button", { name: "Save" }) as HTMLButtonElement).disabled).toBe(true);

    // YAML editor DOM node remains mounted when switching Properties -> YAML -> Trace -> YAML.
    const editorHostBefore = screen.getByLabelText("Workflow YAML editor");
    fireEvent.click(screen.getByRole("tab", { name: "YAML" }));
    expect(screen.getByLabelText("Workflow YAML editor")).toBe(editorHostBefore);
    fireEvent.click(screen.getByRole("tab", { name: "Trace" }));
    expect(screen.getByLabelText("Workflow YAML editor")).toBe(editorHostBefore);
    fireEvent.click(screen.getByRole("tab", { name: "YAML" }));
    expect(screen.getByLabelText("Workflow YAML editor")).toBe(editorHostBefore);

    // Gate node with options renders BOTH unnamed source handle (for `after: [gate]`) and `opt:ok` handle.
    const handles = Array.from(document.querySelectorAll(".react-flow__handle"));
    expect(handles.some((el) => el.getAttribute("data-handleid") === "opt:ok")).toBe(true);
    expect(
      handles.some(
        (el) =>
          el.classList.contains("source") &&
          (!el.getAttribute("data-handleid") || el.getAttribute("data-handleid") === "null"),
      ),
    ).toBe(true);
  });

  async function openWorkflow(
    engine: DomainWasmEngine,
    role: InitializeResult["role"] = "admin",
    access?: "read" | "run",
  ) {
    if (access)
      window.localStorage.setItem(
        "yunta.web.workspaceProject",
        JSON.stringify({ activeWorkspace: "shop", activeProject: "api" }),
      );
    setDomainWasmEngineForTest(engine);
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue({ ...ADMIN_INIT, role });
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "workspace.list")
        return {
          items: [
            {
              id: "shop",
              name: "Shop",
              projects: ["api", "docs"],
              members: [],
              project_access: { api: access, docs: "read" },
            },
          ],
        } as never;
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "provider.models") return [] as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get")
        return {
          name: "work",
          place: access ? { kind: "other_project", project: "api" } : { kind: "project" },
          revision: "rev-1",
          gates: {},
          inputs: [],
          source: "version: 1\nnodes:\n  plan:\n    kind: command\n    script: echo current\n",
        } as never;
      return { items: [] } as never;
    });
    renderStudio(
      "work",
      access ? { place: "other:api" } : {},
      new QueryClient({ defaultOptions: { queries: { retry: false } } }),
    );
    await screen.findByRole("option", { name: "plan" });
  }

  // The role form participates in Studio's pending edits and shared undo history.
  // Reached by: `web/src/features/editor/WorkflowRoles.tsx`, `web/src/features/editor/NodeInspector.tsx`.
  it("opens roles from a step, keeps a rejected draft, and applies it in one undo step", async () => {
    const engine = makeFakeEngine();
    const parse = engine.parseAndCheckWorkflow;
    const reviewer = { cli: "codex", model: "gpt-5.3-codex" } as const;
    engine.parseAndCheckWorkflow = (source) => {
      const result = parse(source);
      const graph = result.graph;
      const step = graph?.nodes[0];
      if (!graph || !step) throw new Error("Expected the plan fixture");
      step.kind = "agent";
      step.properties = [["role", "builder"]];
      graph.properties = [["defaults", null]];
      graph.role_clis = [{ cli: "codex", efforts: ["high"] }];
      if (source.includes("reviewer:")) {
        graph.roles = { reviewer };
        graph.role_bindings = [{ role: "reviewer", source: "workflow", agent_profile: "reviewer" }];
      }
      return result;
    };
    engine.applyWorkflowEdit = (source, edit) =>
      "op" in edit && edit.op === "set_role" && edit.agent_profile?.model === reviewer.model
        ? {
            ok: true,
            source: source.replace(
              "nodes:",
              "defaults:\n  roles:\n    reviewer: {cli: codex, model: gpt-5.3-codex}\nnodes:",
            ),
          }
        : { ok: false, error: "Enter a fixed model ID." };
    await openWorkflow(engine);
    const button = (name: string | RegExp) => screen.getByRole("button", { name });
    fireEvent.click(await screen.findByRole("button", { name: /^Role: builder/ }));
    fireEvent.click(button("Manage roles"));
    await waitFor(() => expect(document.activeElement).toBe(button("Add role")));
    fireEvent.click(button("Add role"));
    const change = (label: string, value: string) =>
      fireEvent.change(screen.getByLabelText(label), { target: { value } });
    change("Role name", "reviewer");
    change("CLI", "codex");
    change("Model ID", "auto");
    change("Select node", "plan");
    expect(screen.getByText(/Apply or cancel the workflow role before continuing/)).toBeTruthy();
    expect(button("Save").hasAttribute("disabled")).toBe(true);
    fireEvent.click(button("Create role"));
    expect(screen.getByRole("alert").textContent).toContain("Enter a fixed model ID.");
    expect((screen.getByLabelText("Model ID") as HTMLInputElement).value).toBe("auto");
    change("Model ID", reviewer.model);
    fireEvent.click(button("Create role"));
    expect(button("Edit role reviewer")).toBeTruthy();
    fireEvent.click(button("Undo"));
    expect(screen.queryByRole("button", { name: "Edit role reviewer" })).toBeNull();
    fireEvent.click(button("Redo"));
    change("Select node", "plan");
    fireEvent.click(button(/^Role: builder/));
    expect(screen.getByRole("radio", { name: /^reviewer/ })).toBeTruthy();
  });

  it("follows actual links in a read-only graph while keeping the same source", async () => {
    const engine = makeFakeEngine();
    const parse = engine.parseAndCheckWorkflow;
    engine.parseAndCheckWorkflow = (source) => {
      const result = parse(source);
      const node = result.graph?.nodes[0];
      if (!result.graph || !node) throw new Error("Expected the plan fixture");
      result.graph.nodes.push({
        ...node,
        id: "ship",
        kind: "command",
        options: [],
        after: ["plan"],
      });
      result.graph.edges.push({
        id: "plan-ship",
        from: "plan",
        to: "ship",
        kind: "after",
        role: "forward",
        style: "open",
        label: "after",
      });
      return result;
    };
    await openWorkflow(engine, "viewer");
    fireEvent.change(screen.getByLabelText("Select node"), { target: { value: "plan" } });
    const focus = screen.getByRole("button", { name: "Focus connections" });
    fireEvent.click(focus);
    expect(focus.getAttribute("aria-pressed")).toBe("true");
    fireEvent.click(screen.getByRole("button", { name: "Fit related" }));
    fireEvent.click(screen.getByRole("button", { name: "1 link" }));
    const dialog = within(await screen.findByRole("dialog"));
    fireEvent.click(dialog.getByRole("button", { name: /To · after ship/ }));
    expect((screen.getByLabelText("Select node") as HTMLSelectElement).value).toBe("ship");
    expect(screen.queryByRole("dialog")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Canvas only" }));
    fireEvent.click(screen.getByRole("button", { name: "Show inspector" }));
    fireEvent.click(screen.getByRole("tab", { name: "Trace" }));
    expect(await screen.findByText(/No runs for this workflow/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Save" })).toBeNull();
  });

  it("validates new node IDs, reviews the applied YAML and undoes a discard", async () => {
    await openWorkflow(makeFakeEngine());
    fireEvent.click(screen.getByRole("button", { name: "Add node" }));
    const field = screen.getByLabelText("New node id");
    fireEvent.change(field, { target: { value: "plan" } });
    expect(screen.getByRole("alert").textContent).toContain("already in use");
    fireEvent.change(field, { target: { value: "review" } });
    fireEvent.click(screen.getByRole("button", { name: /^Gate/ }));
    fireEvent.click(screen.getByRole("button", { name: "Insert gate node" }));
    fireEvent.click(await screen.findByRole("button", { name: "Review edited YAML" }));
    const changes = within(screen.getByRole("region", { name: "Changes since save" }));
    expect(changes.getByText(/kind: gate/)).toBeTruthy();
    fireEvent.click(changes.getByRole("button", { name: "Discard changes" }));
    const confirm = within(await screen.findByRole("dialog"));
    const discard = confirm.getByRole("button", { name: "Discard changes" }) as HTMLButtonElement;
    await waitFor(() => expect(discard.disabled).toBe(false));
    fireEvent.click(discard);
    await screen.findByText(/No changes since/);
    fireEvent.click(screen.getByRole("button", { name: "Undo" }));
    expect(await screen.findByText(/kind: gate/)).toBeTruthy();
  });

  it("keeps pending fields when the user cancels leaving Studio", async () => {
    await openWorkflow(makeFakeEngine());
    const field = await screen.findByLabelText("Node ID");
    fireEvent.change(field, { target: { value: "planning" } });
    fireEvent.click(screen.getByRole("link", { name: "Back to workflows" }));
    const dialog = within(await screen.findByRole("dialog"));
    expect(dialog.getByText(/only applied changes/)).toBeTruthy();
    fireEvent.click(dialog.getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect((screen.getByLabelText("Node ID") as HTMLInputElement).value).toBe("planning");
  });

  it("keeps a read-only workspace project inspectable for a runner", async () => {
    await openWorkflow(makeFakeEngine(), "runner", "read");
    fireEvent.change(screen.getByLabelText("Select node"), { target: { value: "plan" } });
    expect(screen.queryByRole("button", { name: /^(Save|Add node|Connect)$/ })).toBeNull();
    expect(screen.getByText(/Read-only access to shop \/ api/)).toBeTruthy();
  });

  it("offers only writable destinations in the selected workspace", async () => {
    await openWorkflow(makeFakeEngine(), "runner", "run");
    const target = (await screen.findByLabelText("Save destination")) as HTMLSelectElement;
    expect(Array.from(target.options, (o) => o.value)).toEqual(["other:api"]);
    expect(target.value).toBe("other:api");
  });

  it("keeps the graph inspectable for viewers without a write path", async () => {
    await openWorkflow(makeFakeEngine(), "viewer");
    fireEvent.change(screen.getByLabelText("Select node"), { target: { value: "plan" } });
    expect(screen.queryByRole("button", { name: /^(Save|Add node|Connect)$/ })).toBeNull();
    expect(screen.queryByLabelText("Node ID")).toBeNull();
    fireEvent.click(screen.getByRole("tab", { name: "YAML" }));
    expect(
      screen.getByRole("textbox", { name: "Workflow YAML" }).getAttribute("aria-readonly"),
    ).toBe("true");
  });

  it("keeps the YAML and inspector available when graph layout fails", async () => {
    const layout = vi.spyOn(studioLayout, "buildStudioFlowElements").mockImplementation(() => {
      throw new Error("Cannot compute positions");
    });
    await openWorkflow(makeFakeEngine());
    fireEvent.click(await screen.findByRole("button", { name: "Show YAML" }));
    expect(screen.getByLabelText("Workflow YAML editor").textContent).toContain("echo current");
    layout.mockRestore();
    fireEvent.click(screen.getByRole("button", { name: "Retry canvas" }));
    await waitFor(() => expect(document.querySelector(".react-flow__node")).toBeTruthy());
  });

  it("keeps pending values across inspector navigation and waits for Apply before renaming", async () => {
    const engine = makeFakeEngine();
    const parse = engine.parseAndCheckWorkflow;
    engine.parseAndCheckWorkflow = (source) => {
      const result = parse(source);
      const node = result.graph?.nodes[0];
      if (node) {
        node.kind = "command";
        node.options = [];
        node.id = source.includes("prepare:") ? "prepare" : "plan";
        node.properties = [["script", source.includes("echo next") ? "echo next" : "echo current"]];
      }
      return result;
    };
    engine.applyWorkflowEdit = (source, edit) => {
      const op = Array.isArray(edit) ? edit[0] : edit;
      return {
        ok: true,
        source:
          op.op === "rename_node"
            ? source.replace("plan:", "prepare:")
            : source.replace("echo current", "echo next"),
      };
    };
    await openWorkflow(engine);
    const choose = screen.getByLabelText("Select node");
    fireEvent.change(choose, { target: { value: "plan" } });
    const click = (name: string) => fireEvent.click(screen.getByRole("button", { name }));
    const value = (label: string) => (screen.getByLabelText(label) as HTMLInputElement).value;
    fireEvent.change(screen.getByLabelText("Script"), { target: { value: "echo next" } });
    fireEvent.change(screen.getByLabelText("Node ID"), { target: { value: "prepare" } });
    click("Rename");
    expect(screen.getByText(/apply or cancel script/i)).toBeTruthy();
    expect((screen.getByRole("button", { name: "Save" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("tab", { name: "YAML" }));
    fireEvent.click(screen.getByRole("tab", { name: "Properties" }));
    expect(value("Script")).toBe("echo next");
    expect(value("Node ID")).toBe("prepare");
    click("Apply");
    expect(value("Node ID")).toBe("prepare");
    click("Rename");
    click("Undo");
    expect(value("Node ID")).toBe("plan");
    expect(value("Script")).toBe("echo next");
    click("Redo");
    expect(value("Node ID")).toBe("prepare");
  });

  it("unifies structural and YAML undo/redo and requires 2-step confirmation before overwriting on conflict", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-1",
          source: "version: 1\ndescription: Initial\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        throw new YuntaRpcError({
          code: "conflict",
          rule: "stale_revision",
          data: { found: "rev-2-on-disk" },
          problem: "Workflow changed on disk.",
        });
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /add node/i })).toBeTruthy();
    });

    // Apply a structural canvas edit -> Undo becomes enabled, then Redo restores it.
    fireEvent.click(screen.getByRole("button", { name: /add node/i }));
    fireEvent.change(screen.getByLabelText("New node id"), { target: { value: "ship" } });
    fireEvent.click(screen.getByRole("button", { name: /insert agent node/i }));

    const undoBtn = screen.getByRole("button", { name: "Undo" }) as HTMLButtonElement;
    const redoBtn = screen.getByRole("button", { name: "Redo" }) as HTMLButtonElement;
    expect(undoBtn.disabled).toBe(false);
    expect(redoBtn.disabled).toBe(true);

    fireEvent.click(undoBtn);
    expect(redoBtn.disabled).toBe(false);
    fireEvent.click(redoBtn);
    expect(undoBtn.disabled).toBe(false);

    // Save triggers CAS conflict -> clicking Overwrite opens 2-step ConfirmModal (does not save immediately).
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: /overwrite with my yaml/i })).toBeTruthy();
    });
    const savesBeforeConfirm = callSpy.mock.calls.filter(([m]) => m === "workflow.save").length;
    fireEvent.click(screen.getByRole("button", { name: /overwrite with my yaml/i }));
    await waitFor(() => {
      expect(screen.getByRole("dialog", { name: /overwrite fragua/i })).toBeTruthy();
    });
    const savesAfterOpen = callSpy.mock.calls.filter(([m]) => m === "workflow.save").length;
    expect(savesAfterOpen).toBe(savesBeforeConfirm);
  });

  it("opens pack-qualified workflows without place (read-only) and refuses Valid badge when daemon workflow.check fails", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") {
        throw new Error("daemon check unavailable");
      }
      if (method === "workflow.get") {
        return {
          name: "acme/fragua",
          place: { kind: "project" },
          revision: "rev-pack-1",
          source: "version: 1\ndescription: Pack flow\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("acme/fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("workflow.get", { name: "acme/fragua" });
    });
    expect(screen.getByText(/pack-provided workflows are read-only/i)).toBeTruthy();
    expect(screen.queryByRole("button", { name: /^save$/i })).toBeNull();

    // Debounced daemon check fails -> shows Check unavailable, NEVER green Valid!
    await waitFor(
      () => {
        expect(screen.getByText("Check unavailable")).toBeTruthy();
      },
      { timeout: 2_000 },
    );
    expect(screen.queryByText(/^valid$/i)).toBeNull();
  });

  it("preserves concurrent edits and save notice when saving to a different destination place", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let resolveSave!: (val: unknown) => void;
    const savePromise = new Promise((res) => {
      resolveSave = res;
    });
    const savedPayloads: Array<{ source: string; place: { kind: string } }> = [];

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-1",
          source: "version: 1\ndescription: Project flow\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        savedPayloads.push(params as { source: string; place: { kind: string } });
        return (await savePromise) as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(screen.getByLabelText("Save destination")).toBeTruthy();
    });

    // Switch destination from project -> personal layer, then start saving.
    fireEvent.change(screen.getByLabelText("Save destination"), { target: { value: "person" } });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    await waitFor(() => {
      expect(savedPayloads).toHaveLength(1);
    });

    // Make a concurrent edit while the save to `person` is still in flight.
    fireEvent.click(screen.getByRole("button", { name: /add node/i }));
    fireEvent.change(screen.getByLabelText("New node id"), { target: { value: "concurrent" } });
    fireEvent.click(screen.getByRole("button", { name: /insert agent node/i }));

    // Complete the deferred save; URL updates to ?place=person WITHOUT remounting or losing the concurrent edit.
    resolveSave({
      name: "fragua",
      place: { kind: "person" },
      revision: "rev-person-1",
    });

    await waitFor(() => {
      expect(screen.getByText(/saved fragua/i)).toBeTruthy();
    });
    // Concurrent edit stays dirty (the Edited badge remains visible) instead of being wiped!
    expect(screen.getByText("Edited")).toBeTruthy();
  });

  it("preserves unsaved edits and raises conflict if background refresh resolves an unqualified workflow to another place", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let workflowGetCalls = 0;
    const saveCalls: Array<{ place: unknown; expected: unknown }> = [];
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.save") {
        const p = params as { place: unknown; expected: unknown };
        saveCalls.push(p);
        return { name: "fragua", place: p.place, revision: "rev-person-2" } as never;
      }
      if (method === "workflow.get") {
        workflowGetCalls += 1;
        if (workflowGetCalls === 1) {
          return {
            name: "fragua",
            place: { kind: "person" },
            revision: "rev-person-1",
            source: "version: 1\ndescription: Personal copy\nnodes:\n  plan:\n    kind: gate\n",
            gates: {},
            inputs: [],
          } as never;
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-project-new",
          source:
            "version: 1\ndescription: External project copy\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", {}, qc);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /add node/i })).toBeTruthy();
    });

    // Edit the loaded personal copy.
    fireEvent.click(screen.getByRole("button", { name: /add node/i }));
    fireEvent.change(screen.getByLabelText("New node id"), { target: { value: "local-edit" } });
    fireEvent.click(screen.getByRole("button", { name: /insert agent node/i }));
    expect(screen.getByText("Edited")).toBeTruthy();

    // Simulate background invalidation that now resolves unqualified `fragua` to a newly created project file.
    await qc.invalidateQueries({ queryKey: ["workflowSource"] });

    await waitFor(() => {
      expect(screen.getByText(/workflow changed on disk/i)).toBeTruthy();
    });
    expect(screen.getByText("Edited")).toBeTruthy();

    // Confirming Overwrite against the personal destination sends the personal revision (never the project revision).
    fireEvent.click(screen.getByRole("button", { name: /overwrite with my yaml/i }));
    const confirmBtn = await waitFor(
      () => {
        const btn = screen.getByRole("button", { name: /overwrite file/i }) as HTMLButtonElement;
        expect(btn.disabled).toBe(false);
        return btn;
      },
      { timeout: 2_000 },
    );
    fireEvent.click(confirmBtn);
    await waitFor(() => {
      expect(saveCalls).toHaveLength(1);
    });
    expect(saveCalls[0]).toEqual(
      expect.objectContaining({
        place: { kind: "person" },
        expected: { kind: "revision", sha256: "rev-person-1" },
      }),
    );
  });

  it("invalidates an open deletion-conflict Overwrite modal if the original revision is restored byte-for-byte", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-original-A",
          source: "version: 1\ndescription: Original\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        throw new YuntaRpcError({
          code: "conflict",
          rule: "stale_revision",
          data: { found: null },
          problem: "Workflow was deleted on disk.",
        });
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /add node/i })).toBeTruthy();
    });

    // Edit locally, then trigger a deletion conflict (`found: null`).
    fireEvent.click(screen.getByRole("button", { name: /add node/i }));
    fireEvent.change(screen.getByLabelText("New node id"), { target: { value: "edited" } });
    fireEvent.click(screen.getByRole("button", { name: /insert agent node/i }));
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    await waitFor(() => {
      expect(screen.getByText(/rev absent/i)).toBeTruthy();
    });

    // Open Overwrite confirmation and wait until it arms with the `absent` key.
    fireEvent.click(screen.getByRole("button", { name: /overwrite with my yaml/i }));
    await waitFor(
      () => {
        const btn = screen.getByRole("button", { name: /overwrite file/i }) as HTMLButtonElement;
        expect(btn.disabled).toBe(false);
      },
      { timeout: 2_000 },
    );

    // Restore the exact original file byte-for-byte on disk and refresh `workflowSource`.
    await qc.refetchQueries({ queryKey: ["workflowSource"] });

    // ConfirmModal MUST immediately detect the restored revision and disable Overwrite!
    await waitFor(() => {
      expect(
        screen.getByText(/underlying state changed while this confirmation was open/i),
      ).toBeTruthy();
    });
    expect(screen.getByText(/disk revision: rev-original-A/i)).toBeTruthy();
    expect(
      (screen.getByRole("button", { name: /overwrite file/i }) as HTMLButtonElement).disabled,
    ).toBe(true);
  });

  it("ignores pre-conflict in-flight refetches and unrelated-place refetches when reconciling save conflicts", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let rejectSave!: (err: unknown) => void;
    const savePromise = new Promise((_, rej) => {
      rejectSave = rej;
    });

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-A",
          source: "version: 1\ndescription: Project\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        return (await savePromise) as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(screen.getByLabelText("Save destination")).toBeTruthy();
    });

    // Switch destination to personal layer and start a deferred save.
    fireEvent.change(screen.getByLabelText("Save destination"), { target: { value: "person" } });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    // A background refetch of the project source completes BEFORE workflow.save rejects.
    await qc.refetchQueries({ queryKey: ["workflowSource"] });

    // Now the deferred personal-layer save fails with a conflict in `person`.
    rejectSave(
      new YuntaRpcError({
        code: "conflict",
        rule: "stale_revision",
        data: { found: "rev-person-99" },
        problem: "Personal workflow already exists.",
      }),
    );

    await waitFor(() => {
      expect(screen.getByText(/rev rev-person/i)).toBeTruthy();
    });

    // Open Overwrite modal -> must show rev-person-99 and stay armed even after another project-source refetch!
    fireEvent.click(screen.getByRole("button", { name: /overwrite with my yaml/i }));
    await waitFor(
      () => {
        const btn = screen.getByRole("button", { name: /overwrite file/i }) as HTMLButtonElement;
        expect(btn.disabled).toBe(false);
      },
      { timeout: 2_000 },
    );
    expect(screen.getByText(/disk revision: rev-person-99/i)).toBeTruthy();

    await act(async () => {
      await qc.refetchQueries({ queryKey: ["workflowSource"] });
      await Promise.resolve();
    });
    expect(screen.getByText(/disk revision: rev-person-99/i)).toBeTruthy();
    expect(
      (screen.getByRole("button", { name: /overwrite file/i }) as HTMLButtonElement).disabled,
    ).toBe(false);
  });

  it("ignores a delayed pre-conflict workflow.get response that resolves after a deletion conflict", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let getCount = 0;
    let resolveDelayedGet!: (val: unknown) => void;
    const delayedGetPromise = new Promise((res) => {
      resolveDelayedGet = res;
    });
    let rejectSave!: (err: unknown) => void;
    const savePromise = new Promise((_, rej) => {
      rejectSave = rej;
    });

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        getCount += 1;
        if (getCount === 1) {
          return {
            name: "fragua",
            place: { kind: "project" },
            revision: "rev-original-A",
            source: "version: 1\ndescription: Initial\nnodes:\n  plan:\n    kind: gate\n",
            gates: {},
            inputs: [],
          } as never;
        }
        return (await delayedGetPromise) as never;
      }
      if (method === "workflow.save") {
        return (await savePromise) as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^save$/i })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    // Start a workflow.get refetch BEFORE workflow.save rejects, leaving it in flight.
    const inflightRefetch = qc.refetchQueries({ queryKey: ["workflowSource"] });
    await waitFor(() => {
      expect(getCount).toBe(2);
    });

    // Save rejects with deletion conflict (found: null) while GET #2 is still in flight.
    rejectSave(
      new YuntaRpcError({
        code: "conflict",
        rule: "stale_revision",
        data: { found: null },
        problem: "Workflow file is absent on disk.",
      }),
    );

    await waitFor(() => {
      expect(screen.getByText(/rev absent/i)).toBeTruthy();
    });

    // Now the delayed pre-conflict GET resolves with the stale pre-deletion revision.
    await act(async () => {
      resolveDelayedGet({
        name: "fragua",
        place: { kind: "project" },
        revision: "rev-original-A",
        source: "version: 1\ndescription: Initial\nnodes:\n  plan:\n    kind: gate\n",
        gates: {},
        inputs: [],
      });
      await inflightRefetch;
      await Promise.resolve();
    });

    // Conflict must remain absent (not overwritten by the pre-conflict GET).
    expect(screen.getByText(/rev absent/i)).toBeTruthy();
    expect(screen.queryByText(/rev rev-orig/i)).toBeNull();
  });

  it("preserves selected destination and submitted YAML when a background refresh arrives during a pending save", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let getCount = 0;
    let saveCalls = 0;
    const savedPayloads: Array<{ place?: unknown; source?: string }> = [];
    let rejectSave!: (err: unknown) => void;
    const savePromise = new Promise((_, rej) => {
      rejectSave = rej;
    });

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        getCount += 1;
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: getCount === 1 ? "rev-proj-A" : "rev-proj-B",
          source:
            getCount === 1
              ? "version: 1\ndescription: Project A\nnodes:\n  plan:\n    kind: gate\n"
              : "version: 1\ndescription: Project B\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        saveCalls += 1;
        savedPayloads.push((params ?? {}) as { place?: unknown; source?: string });
        if (saveCalls === 1) {
          return (await savePromise) as never;
        }
        return {
          name: "fragua",
          place: { kind: "person" },
          revision: "rev-person-43",
        } as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(screen.getByLabelText("Save destination")).toBeTruthy();
    });

    // Switch destination to Personal without editing YAML and submit Save.
    fireEvent.change(screen.getByLabelText("Save destination"), { target: { value: "person" } });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    // A background refresh returns Project B while the Personal save is still pending.
    await act(async () => {
      await qc.refetchQueries({ queryKey: ["workflowSource"] });
      await Promise.resolve();
    });

    // Save rejects with a Personal-layer conflict.
    rejectSave(
      new YuntaRpcError({
        code: "conflict",
        rule: "stale_revision",
        data: { found: "rev-person-42" },
        problem: "Personal workflow already exists.",
      }),
    );

    await waitFor(() => {
      expect(screen.getByText(/rev rev-person/i)).toBeTruthy();
    });

    // Destination must still be Personal (not reset to Project) and Overwrite must submit Project A to Personal.
    expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe("person");
    fireEvent.click(screen.getByRole("button", { name: /overwrite with my yaml/i }));
    await waitFor(
      () => {
        const btn = screen.getByRole("button", { name: /overwrite file/i }) as HTMLButtonElement;
        expect(btn.disabled).toBe(false);
      },
      { timeout: 2_000 },
    );
    expect(screen.getByText(/disk revision: rev-person-42/i)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /overwrite file/i }));
    await waitFor(() => {
      expect(savedPayloads).toHaveLength(2);
    });
    expect(savedPayloads[1]?.place).toEqual({ kind: "person" });
    expect(savedPayloads[1]?.source).toContain("description: Project A");
  });

  it("invalidates an open revision-conflict Overwrite modal on workflow not_found while ignoring project not_found", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let mode: "ok" | "project_missing" | "workflow_missing" = "ok";
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        if (mode === "project_missing") {
          throw new YuntaRpcError({
            code: "not_found",
            rule: "not_found",
            data: { entity: "project", id: "beta" },
            problem: "project `beta` was not found",
            fix: "verify `project` identifier `beta` exists",
          });
        }
        if (mode === "workflow_missing") {
          throw new YuntaRpcError({
            code: "not_found",
            rule: "not_found",
            data: { entity: "workflow", id: "fragua" },
            problem: "workflow `fragua` was not found",
            fix: "verify `workflow` identifier `fragua` exists",
          });
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-original-A",
          source: "version: 1\ndescription: Initial\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        throw new YuntaRpcError({
          code: "conflict",
          rule: "stale_revision",
          data: { found: "rev-disk-B" },
          problem: "Workflow changed on disk.",
        });
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^save$/i })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(screen.getByText(/rev rev-disk-B/i)).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: /overwrite with my yaml/i }));
    await waitFor(
      () => {
        const btn = screen.getByRole("button", { name: /overwrite file/i }) as HTMLButtonElement;
        expect(btn.disabled).toBe(false);
      },
      { timeout: 2_000 },
    );
    expect(screen.getByText(/disk revision: rev-disk-B/i)).toBeTruthy();

    // Missing project error must NOT be misclassified as workflow deletion.
    mode = "project_missing";
    await act(async () => {
      await qc.refetchQueries({ queryKey: ["workflowSource"] });
      await Promise.resolve();
    });
    expect(screen.getByText(/disk revision: rev-disk-B/i)).toBeTruthy();
    expect(
      (screen.getByRole("button", { name: /overwrite file/i }) as HTMLButtonElement).disabled,
    ).toBe(false);

    // Authoritative workflow not_found invalidates the modal to absent.
    mode = "workflow_missing";
    await act(async () => {
      await qc.refetchQueries({ queryKey: ["workflowSource"] });
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(
        screen.getByText(/underlying state changed while this confirmation was open/i),
      ).toBeTruthy();
    });
    expect(screen.getByText(/disk revision: absent/i)).toBeTruthy();
    expect(
      (screen.getByRole("button", { name: /overwrite file/i }) as HTMLButtonElement).disabled,
    ).toBe(true);
  });

  it("invalidates an unqualified project revision conflict when deletion falls back to a personal copy", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let projectDeleted = false;
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        if (projectDeleted) {
          return {
            name: "fragua",
            place: { kind: "person" },
            revision: "rev-person-fallback",
            source: "version: 1\ndescription: Personal fallback\nnodes:\n  plan:\n    kind: gate\n",
            gates: {},
            inputs: [],
          } as never;
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-A",
          source: "version: 1\ndescription: Project copy\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        throw new YuntaRpcError({
          code: "conflict",
          rule: "stale_revision",
          data: { found: "rev-proj-B" },
          problem: "Workflow changed on disk.",
        });
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    // Unqualified route (no ?place=).
    renderStudio("fragua", {}, qc);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^save$/i })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(screen.getByText(/rev rev-proj-B/i)).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: /overwrite with my yaml/i }));
    await waitFor(
      () => {
        const btn = screen.getByRole("button", { name: /overwrite file/i }) as HTMLButtonElement;
        expect(btn.disabled).toBe(false);
      },
      { timeout: 2_000 },
    );

    // Deleting the project file causes unqualified workflow.get to fall through to the personal copy.
    projectDeleted = true;
    await act(async () => {
      await qc.refetchQueries({ queryKey: ["workflowSource"] });
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(
        screen.getByText(/underlying state changed while this confirmation was open/i),
      ).toBeTruthy();
    });
    expect(screen.getByText(/disk revision: absent/i)).toBeTruthy();
    expect(
      (screen.getByRole("button", { name: /overwrite file/i }) as HTMLButtonElement).disabled,
    ).toBe(true);
  });

  it("keeps conflict active and preserves edits when Reload fails instead of hydrating stale cache", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let failReload = false;
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        if (failReload) {
          throw new YuntaRpcError({
            code: "not_found",
            rule: "not_found",
            data: { entity: "workflow", id: "fragua" },
            problem: "Workflow file is missing on disk.",
          });
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-A",
          source: "version: 1\ndescription: Initial\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        throw new YuntaRpcError({
          code: "conflict",
          rule: "stale_revision",
          data: { found: "rev-proj-B" },
          problem: "Workflow changed on disk.",
        });
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^save$/i })).toBeTruthy();
    });

    // Make a local edit via Add node so we can verify edits are NOT discarded on failed Reload.
    fireEvent.click(screen.getByRole("button", { name: /add node/i }));
    fireEvent.change(screen.getByLabelText("New node id"), { target: { value: "verify" } });
    fireEvent.click(screen.getByRole("button", { name: /insert agent node/i }));
    expect(screen.getByText("Edited")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(screen.getByText(/rev rev-proj-B/i)).toBeTruthy();
    });

    // Now Reload fails because the file was deleted on disk.
    failReload = true;
    fireEvent.click(screen.getByRole("button", { name: /^reload$/i }));

    // The banner turns to rev absent in a render after the one that shows the error, so both are
    // awaited together.
    await waitFor(() => {
      expect(screen.getByText(/workflow file is missing on disk/i)).toBeTruthy();
      expect(screen.getByText(/rev absent/i)).toBeTruthy();
    });
    // The conflict stays active: Save stays disabled and the local edit stays unsaved.
    expect(screen.getByText("Edited")).toBeTruthy();
    expect((screen.getByRole("button", { name: /^save$/i }) as HTMLButtonElement).disabled).toBe(
      true,
    );
  });

  it("locks editing during Reload, fetches the conflicting destination explicitly, and clears save errors on success", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let resolvePersonalReload!: (val: unknown) => void;
    const personalReloadPromise = new Promise((res) => {
      resolvePersonalReload = res;
    });
    const getPlaces: Array<unknown> = [];

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        const place = (params as { place?: { kind?: string } } | undefined)?.place;
        getPlaces.push(place);
        if (place?.kind === "person") {
          return (await personalReloadPromise) as never;
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-A",
          source: "version: 1\ndescription: Project\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        throw new YuntaRpcError({
          code: "conflict",
          rule: "stale_revision",
          data: { found: "rev-person-99" },
          problem: "Personal workflow already exists.",
        });
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(screen.getByLabelText("Save destination")).toBeTruthy();
    });

    // Switch destination to Personal and trigger a conflict on Personal.
    fireEvent.change(screen.getByLabelText("Save destination"), { target: { value: "person" } });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(screen.getByText(/rev rev-person/i)).toBeTruthy();
    });

    // Click Reload -> must fetch `person` explicitly and lock editing while Reload is in flight.
    fireEvent.click(screen.getByRole("button", { name: /^reload$/i }));
    await waitFor(() => {
      expect(getPlaces.some((p) => (p as { kind?: string } | undefined)?.kind === "person")).toBe(
        true,
      );
    });
    expect((screen.getByRole("button", { name: /add node/i }) as HTMLButtonElement).disabled).toBe(
      true,
    );
    expect((screen.getByLabelText("Save destination") as HTMLSelectElement).disabled).toBe(true);

    // Resolve the Personal reload -> clears conflict AND previous save error, keeps destination on Personal.
    await act(async () => {
      resolvePersonalReload({
        name: "fragua",
        place: { kind: "person" },
        revision: "rev-person-99",
        source: "version: 1\ndescription: Personal latest\nnodes:\n  plan:\n    kind: gate\n",
        gates: {},
        inputs: [],
      });
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(screen.queryByText(/workflow changed on disk/i)).toBeNull();
    });
    expect(screen.queryByText(/personal workflow already exists/i)).toBeNull();
    expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe("person");
    expect((screen.getByRole("button", { name: /add node/i }) as HTMLButtonElement).disabled).toBe(
      false,
    );
  });

  it("records project absence on first background fallback to personal so Overwrite submits absent immediately", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let projectDeleted = false;
    const savedExpected: Array<{ place?: unknown; expected?: unknown }> = [];
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        if (projectDeleted) {
          return {
            name: "fragua",
            place: { kind: "person" },
            revision: "rev-person-fallback",
            source: "version: 1\ndescription: Personal fallback\nnodes:\n  plan:\n    kind: gate\n",
            gates: {},
            inputs: [],
          } as never;
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-A",
          source: "version: 1\ndescription: Project copy\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        const p = (params ?? {}) as { place?: unknown; expected?: unknown };
        savedExpected.push({ place: p.place, expected: p.expected });
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-restored",
        } as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    // Unqualified route resolving initially to project.
    renderStudio("fragua", {}, qc);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /add node/i })).toBeTruthy();
    });

    // Make a local edit (no prior conflict yet).
    fireEvent.click(screen.getByRole("button", { name: /add node/i }));
    fireEvent.change(screen.getByLabelText("New node id"), { target: { value: "edited" } });
    fireEvent.click(screen.getByRole("button", { name: /insert agent node/i }));

    // Project copy is deleted externally and background refresh falls through to personal copy.
    projectDeleted = true;
    await act(async () => {
      await qc.refetchQueries({ queryKey: ["workflowSource"] });
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(screen.getByText(/rev absent/i)).toBeTruthy();
    });

    // Overwrite immediately targets project with expected: { kind: "absent" } on first submit.
    fireEvent.click(screen.getByRole("button", { name: /overwrite with my yaml/i }));
    await waitFor(
      () => {
        const btn = screen.getByRole("button", { name: /overwrite file/i }) as HTMLButtonElement;
        expect(btn.disabled).toBe(false);
      },
      { timeout: 2_000 },
    );
    expect(screen.getByText(/target destination: project · disk revision: absent/i)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /overwrite file/i }));
    await waitFor(() => {
      expect(savedExpected).toHaveLength(1);
    });
    expect(savedExpected[0]?.place).toEqual({ kind: "project" });
    expect(savedExpected[0]?.expected).toEqual({ kind: "absent" });
  });

  it("ignores a delayed Reload response after navigating away from the workflow", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let resolvePersonalReload!: (val: unknown) => void;
    const personalReloadPromise = new Promise((res) => {
      resolvePersonalReload = res;
    });

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        const place = (params as { place?: { kind?: string } } | undefined)?.place;
        if (place?.kind === "person") {
          return (await personalReloadPromise) as never;
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-A",
          source: "version: 1\ndescription: Project\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        throw new YuntaRpcError({
          code: "conflict",
          rule: "stale_revision",
          data: { found: "rev-person-99" },
          problem: "Personal workflow already exists.",
        });
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(screen.getByLabelText("Save destination")).toBeTruthy();
    });

    fireEvent.change(screen.getByLabelText("Save destination"), { target: { value: "person" } });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(screen.getByText(/rev rev-person/i)).toBeTruthy();
    });

    // Start cross-destination Reload, then navigate away to /editor before it resolves.
    fireEvent.click(screen.getByRole("button", { name: /^reload$/i }));
    fireEvent.click(screen.getByRole("link", { name: /workflows/i }));
    await waitFor(() => {
      expect(screen.getByText("Workflows list")).toBeTruthy();
    });

    // Delayed Reload resolves after unmount -> must NOT navigate back or populate cache.
    await act(async () => {
      resolvePersonalReload({
        name: "fragua",
        place: { kind: "person" },
        revision: "rev-person-99",
        source: "version: 1\ndescription: Personal\nnodes:\n  plan:\n    kind: gate\n",
        gates: {},
        inputs: [],
      });
      await Promise.resolve();
    });

    expect(screen.getByText("Workflows list")).toBeTruthy();
    expect(qc.getQueryData(["workflowSource", "fragua", { kind: "person" }])).toBeUndefined();
  });

  it("advances conflict baselines when explicit Reload confirms deletion so older refreshes do not revert absent", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let unqualifiedCalls = 0;
    let deletedOnDisk = false;
    let rejectExplicitReload!: (err: unknown) => void;
    const explicitReloadPromise = new Promise((_, rej) => {
      rejectExplicitReload = rej;
    });

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        const place = (params as { place?: { kind?: string } } | undefined)?.place;
        if (place?.kind === "project") {
          return (await explicitReloadPromise) as never;
        }
        unqualifiedCalls += 1;
        if (deletedOnDisk) {
          throw new YuntaRpcError({
            code: "not_found",
            rule: "not_found",
            data: { entity: "workflow", id: "fragua" },
            problem: "Workflow file is absent.",
          });
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: unqualifiedCalls === 1 ? "rev-proj-A" : "rev-proj-B",
          source: "version: 1\ndescription: Project\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        throw new YuntaRpcError({
          code: "conflict",
          rule: "stale_revision",
          data: { found: "rev-proj-B" },
          problem: "Workflow changed on disk.",
        });
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const first = renderStudio("fragua", {}, qc);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^save$/i })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(screen.getByText(/rev rev-proj-B/i)).toBeTruthy();
    });

    // Start explicit Reload (deferred) for the conflicted project destination.
    fireEvent.click(screen.getByRole("button", { name: /^reload$/i }));

    // While Reload is locked, an older background unqualified refresh settles with stale rev-proj-B.
    await act(async () => {
      await qc.refetchQueries({ queryKey: ["workflowSource"] });
      await Promise.resolve();
    });
    expect(unqualifiedCalls).toBe(2);

    // Explicit Reload now confirms workflow deletion.
    deletedOnDisk = true;
    await act(async () => {
      rejectExplicitReload(
        new YuntaRpcError({
          code: "not_found",
          rule: "not_found",
          data: { entity: "workflow", id: "fragua" },
          problem: "Workflow file is absent.",
        }),
      );
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(screen.getByText(/rev absent/i)).toBeTruthy();
    });
    // Hydration unlocking must NOT revert conflictSha back to rev-proj-B.
    expect(screen.queryByText(/rev rev-proj-B/i)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /overwrite with my yaml/i }));
    await waitFor(() => {
      expect(screen.getByText(/disk revision: absent/i)).toBeTruthy();
    });

    // Unmounting and remounting within the 10-second staleTime must NOT hydrate the deleted revision.
    first.unmount();
    expect(qc.getQueryData(["workflowSource", "fragua", null])).toBeUndefined();

    renderStudio("fragua", {}, qc);
    await waitFor(() => {
      expect(unqualifiedCalls).toBe(3);
    });
    expect(qc.getQueryData(["workflowSource", "fragua", null])).toBeUndefined();
  });

  it("ignores a delayed save completion after switching to another ?place= route on the same workflow", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let resolveSave!: (val: unknown) => void;
    const savePromise = new Promise((res) => {
      resolveSave = res;
    });

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: ["beta=/tmp/beta"] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        const place = (params as { place?: { kind?: string; project?: string } } | undefined)
          ?.place;
        if (place?.kind === "other_project") {
          return {
            name: "fragua",
            place: { kind: "other_project", project: "beta" },
            revision: "rev-beta-1",
            source: "version: 1\ndescription: Beta\nnodes:\n  plan:\n    kind: gate\n",
            gates: {},
            inputs: [],
          } as never;
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-1",
          source: "version: 1\ndescription: Project\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        return (await savePromise) as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const { router } = renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(screen.getByLabelText("Save destination")).toBeTruthy();
    });

    // Start a deferred cross-destination save from project to person.
    fireEvent.change(screen.getByLabelText("Save destination"), { target: { value: "person" } });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    // While Save is pending, navigate to another ?place= on the SAME workflow (keeps Studio mounted).
    await act(async () => {
      await router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: { place: "other:beta" },
      });
      await Promise.resolve();
    });

    // Now the earlier save to `person` resolves -> must NOT navigate back to `?place=person` or replace state.
    await act(async () => {
      resolveSave({
        name: "fragua",
        place: { kind: "person" },
        revision: "rev-person-new",
      });
      await Promise.resolve();
    });

    expect(router.state.location.searchStr).toContain("other%3Abeta");
    expect(screen.queryByText(/saved fragua/i)).toBeNull();
    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
        "other:beta",
      );
    });
  });

  it("resets destination and template when switching ?place= from an existing workflow to a missing one", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    const savedPayloads: Array<{ place?: unknown; expected?: unknown }> = [];
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        const place = (params as { place?: { kind?: string } } | undefined)?.place;
        if (place?.kind === "person") {
          throw new YuntaRpcError({
            code: "not_found",
            rule: "not_found",
            data: { entity: "workflow", id: "fragua" },
            problem: "workflow `fragua` was not found",
            fix: "verify `workflow` identifier `fragua` exists",
          });
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-1",
          source: "version: 1\ndescription: Project copy\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        const p = (params ?? {}) as { place?: unknown; expected?: unknown };
        savedPayloads.push({ place: p.place, expected: p.expected });
        return { name: "fragua", place: p.place, revision: "rev-person-new" } as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const { router } = renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
        "project",
      );
    });

    // Switch ?place= on the same workflow to a missing personal workflow.
    await act(async () => {
      await router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: { place: "person" },
      });
      await Promise.resolve();
    });

    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe("person");
    });

    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(savedPayloads).toHaveLength(1);
    });
    expect(savedPayloads[0]?.place).toEqual({ kind: "person" });
    expect(savedPayloads[0]?.expected).toEqual({ kind: "absent" });
  });

  it("evicts deleted cache and hides delayed save errors when a save fails after switching ?place=", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let rejectSave!: (err: unknown) => void;
    const savePromise = new Promise((_, rej) => {
      rejectSave = rej;
    });

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: ["beta=/tmp/beta"] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        const place = (params as { place?: { kind?: string } } | undefined)?.place;
        if (place?.kind === "other_project") {
          return {
            name: "fragua",
            place: { kind: "other_project", project: "beta" },
            revision: "rev-beta-1",
            source: "version: 1\ndescription: Beta\nnodes:\n  plan:\n    kind: gate\n",
            gates: {},
            inputs: [],
          } as never;
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-1",
          source: "version: 1\ndescription: Project\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        return (await savePromise) as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const { router } = renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^save$/i })).toBeTruthy();
    });

    // Start deferred save on project, then switch ?place= to other:beta before save fails.
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await act(async () => {
      await router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: { place: "other:beta" },
      });
      await Promise.resolve();
    });

    // Now the earlier project save fails with a deletion conflict (`found: null`).
    await act(async () => {
      rejectSave(
        new YuntaRpcError({
          code: "conflict",
          rule: "stale_revision",
          data: { found: null },
          problem: "Deleted on project disk.",
        }),
      );
      await Promise.resolve();
    });

    // Deleted project cache entry must be evicted immediately, and no error banner appears on other:beta.
    expect(qc.getQueryData(["workflowSource", "fragua", { kind: "project" }])).toBeUndefined();
    expect(screen.queryByText(/deleted on project disk/i)).toBeNull();
    expect(screen.queryByText(/workflow changed on disk/i)).toBeNull();
  });

  it("preserves unsaved edits when switching to a missing ?place= and resets destination on clean round-trip back", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    const savedPayloads: Array<{ place?: unknown; expected?: unknown }> = [];
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        const place = (params as { place?: { kind?: string } } | undefined)?.place;
        if (place?.kind === "person") {
          throw new YuntaRpcError({
            code: "not_found",
            rule: "not_found",
            data: { entity: "workflow", id: "fragua" },
            problem: "workflow `fragua` was not found",
            fix: "verify `workflow` identifier `fragua` exists",
          });
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-1",
          source: "version: 1\ndescription: Project copy\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        const p = (params ?? {}) as { place?: unknown; expected?: unknown };
        savedPayloads.push({ place: p.place, expected: p.expected });
        return { name: "fragua", place: p.place, revision: "rev-proj-2" } as never;
      }
      return {} as never;
    });

    // 1. Clean round-trip: project -> missing person -> back to project -> Save must target project with rev-proj-1.
    const qcClean = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const cleanView = renderStudio("fragua", { place: "project" }, qcClean);

    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
        "project",
      );
    });

    await act(async () => {
      await cleanView.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: { place: "person" },
      });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe("person");
    });

    await act(async () => {
      await cleanView.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: { place: "project" },
      });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
        "project",
      );
    });

    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(savedPayloads).toHaveLength(1);
    });
    expect(savedPayloads[0]?.place).toEqual({ kind: "project" });
    expect(savedPayloads[0]?.expected).toEqual({ kind: "revision", sha256: "rev-proj-1" });
    cleanView.unmount();

    // 2. Dirty switch: edit project workflow, then switch to missing person -> edits preserved via conflict!
    const qcDirty = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const dirtyView = renderStudio("fragua", { place: "project" }, qcDirty);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /add node/i })).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: /add node/i }));
    fireEvent.change(screen.getByLabelText("New node id"), { target: { value: "keep-me" } });
    fireEvent.click(screen.getByRole("button", { name: /insert agent node/i }));
    expect(screen.getByText("Edited")).toBeTruthy();

    await act(async () => {
      await dirtyView.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: { place: "person" },
      });
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(screen.getByText(/rev absent/i)).toBeTruthy();
    });
    expect(screen.getByText("Edited")).toBeTruthy();
    expect((screen.getByRole("button", { name: /^save$/i }) as HTMLButtonElement).disabled).toBe(
      true,
    );

    // Dirty round-trip back to project must restore destination to project and submit rev-proj-1.
    await act(async () => {
      await dirtyView.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: { place: "project" },
      });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
        "project",
      );
    });
    expect(screen.getByText("Edited")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(savedPayloads).toHaveLength(2);
    });
    expect(savedPayloads[1]?.place).toEqual({ kind: "project" });
    expect(savedPayloads[1]?.expected).toEqual({ kind: "revision", sha256: "rev-proj-1" });
  });

  it("surfaces refresh errors on cached destinations and refreshes remounted editors on delayed found:null", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let failBetaRefresh = false;
    let projectDeleted = false;
    let projectGetCount = 0;
    let rejectSave!: (err: unknown) => void;
    const savePromise = new Promise((_, rej) => {
      rejectSave = rej;
    });

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: ["beta=/tmp/beta"] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        const place = (params as { place?: { kind?: string } } | undefined)?.place;
        if (place?.kind === "other_project") {
          if (failBetaRefresh) {
            throw new YuntaRpcError({
              code: "refused",
              rule: "permission_denied",
              problem: "Beta access revoked.",
            });
          }
          return {
            name: "fragua",
            place: { kind: "other_project", project: "beta" },
            revision: "rev-beta-1",
            source: "version: 1\ndescription: Beta\nnodes:\n  plan:\n    kind: gate\n",
            gates: {},
            inputs: [],
          } as never;
        }
        projectGetCount += 1;
        if (projectDeleted) {
          throw new YuntaRpcError({
            code: "not_found",
            rule: "not_found",
            data: { entity: "workflow", id: "fragua" },
            problem: "workflow `fragua` was not found",
            fix: "verify `workflow` identifier `fragua` exists",
          });
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-1",
          source: "version: 1\ndescription: Project\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        return (await savePromise) as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const first = renderStudio("fragua", { place: "other:beta" }, qc);

    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
        "other:beta",
      );
    });

    // Cached beta becomes stale and its refresh fails with permission_denied.
    failBetaRefresh = true;
    await act(async () => {
      await qc.refetchQueries({ queryKey: ["workflowSource", "fragua"] });
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(screen.getByText(/beta access revoked/i)).toBeTruthy();
    });
    expect(screen.getByRole("button", { name: /retry/i })).toBeTruthy();
    expect((screen.getByRole("button", { name: /^save$/i }) as HTMLButtonElement).disabled).toBe(
      true,
    );
    first.unmount();

    // Now test remounting BEFORE a prior instance's deletion conflict (`found: null`) settles.
    const second = renderStudio("fragua", { place: "project" }, qc);
    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^save$/i })).toBeTruthy();
    });
    const getsBeforeSave = projectGetCount;
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    second.unmount();

    // Remount Studio on the same workflow within staleTime BEFORE found: null settles.
    renderStudio("fragua", { place: "project" }, qc);
    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^save$/i })).toBeTruthy();
    });

    // Now the deleted file settles with found: null from the unmounted instance's save.
    projectDeleted = true;
    await act(async () => {
      rejectSave(
        new YuntaRpcError({
          code: "conflict",
          rule: "stale_revision",
          data: { found: null },
          problem: "Deleted on disk.",
        }),
      );
      await Promise.resolve();
    });

    // Mutation-level onError resets & refetches the active query so the remounted editor clears deleted YAML.
    await waitFor(() => {
      expect(projectGetCount).toBeGreaterThan(getsBeforeSave);
    });
    expect(qc.getQueryData(["workflowSource", "fragua", { kind: "project" }])).toBeUndefined();
    fireEvent.click(screen.getByRole("tab", { name: /^yaml$/i }));
    await waitFor(() => {
      expect(document.body.textContent).toContain("Custom workflow");
    });
    expect(document.body.textContent).not.toContain("description: Project");
  });

  it("restores destination on unqualified dirty round-trip, preserves personal origin on disappearance, and renders refresh errors alongside save errors", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let mode: "unqualified_project" | "personal_only" = "unqualified_project";
    let personalDeleted = false;
    let failRefresh = false;
    const savedPayloads: Array<{ place?: unknown; expected?: unknown }> = [];

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        if (failRefresh) {
          throw new YuntaRpcError({
            code: "internal",
            rule: "daemon_unavailable",
            problem: "Background refresh failed.",
          });
        }
        const place = (params as { place?: { kind?: string } } | undefined)?.place;
        if (mode === "unqualified_project") {
          if (place?.kind === "person") {
            throw new YuntaRpcError({
              code: "not_found",
              rule: "not_found",
              data: { entity: "workflow", id: "fragua" },
              problem: "workflow `fragua` was not found",
              fix: "verify `workflow` identifier `fragua` exists",
            });
          }
          return {
            name: "fragua",
            place: { kind: "project" },
            revision: "rev-proj-1",
            source: "version: 1\ndescription: Project\nnodes:\n  plan:\n    kind: gate\n",
            gates: {},
            inputs: [],
          } as never;
        }
        if (personalDeleted) {
          throw new YuntaRpcError({
            code: "not_found",
            rule: "not_found",
            data: { entity: "workflow", id: "fragua" },
            problem: "workflow `fragua` was not found",
            fix: "verify `workflow` identifier `fragua` exists",
          });
        }
        return {
          name: "fragua",
          place: { kind: "person" },
          revision: "rev-person-1",
          source: "version: 1\ndescription: Personal\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        if (failRefresh) {
          throw new YuntaRpcError({
            code: "invalid",
            rule: "save_failed",
            problem: "Non-conflict save failure.",
          });
        }
        const p = (params ?? {}) as { place?: unknown; expected?: unknown };
        savedPayloads.push({ place: p.place, expected: p.expected });
        return { name: "fragua", place: p.place, revision: "rev-saved" } as never;
      }
      return {} as never;
    });

    // 1. Unqualified dirty round-trip: /editor/fragua (project) -> ?place=person (missing) -> /editor/fragua.
    const qc1 = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const viewA = renderStudio("fragua", {}, qc1);
    await waitFor(() => {
      expect(screen.getByRole("button", { name: /add node/i })).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: /add node/i }));
    fireEvent.change(screen.getByLabelText("New node id"), { target: { value: "step-a" } });
    fireEvent.click(screen.getByRole("button", { name: /insert agent node/i }));

    await act(async () => {
      await viewA.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: { place: "person" },
      });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.getByText(/rev absent/i)).toBeTruthy();
    });

    // Return to unqualified /editor/fragua -> must restore savePlace to project and submit rev-proj-1.
    await act(async () => {
      await viewA.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: {},
      });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
        "project",
      );
    });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(savedPayloads).toHaveLength(1);
    });
    expect(savedPayloads[0]?.place).toEqual({ kind: "project" });
    expect(savedPayloads[0]?.expected).toEqual({ kind: "revision", sha256: "rev-proj-1" });

    // Non-conflict save error + failed refresh must display BOTH errors with Retry intact.
    failRefresh = true;
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(screen.getByText(/non-conflict save failure/i)).toBeTruthy();
    });
    await act(async () => {
      await qc1.refetchQueries({ queryKey: ["workflowSource", "fragua"] });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.getByText(/background refresh failed/i)).toBeTruthy();
    });
    expect(screen.getByText(/non-conflict save failure/i)).toBeTruthy();
    expect(screen.getByRole("button", { name: /retry/i })).toBeTruthy();
    viewA.unmount();

    // 2. Unqualified personal workflow disappearing on refresh preserves personal origin for Overwrite.
    failRefresh = false;
    mode = "personal_only";
    const qc2 = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", {}, qc2);
    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe("person");
    });
    fireEvent.click(screen.getByRole("button", { name: /add node/i }));
    fireEvent.change(screen.getByLabelText("New node id"), { target: { value: "keep-person" } });
    fireEvent.click(screen.getByRole("button", { name: /insert agent node/i }));

    personalDeleted = true;
    await act(async () => {
      await qc2.refetchQueries({ queryKey: ["workflowSource", "fragua"] });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.getByText(/rev absent/i)).toBeTruthy();
    });
    expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe("person");
    fireEvent.click(screen.getByRole("button", { name: /overwrite with my yaml/i }));
    await waitFor(
      () => {
        const btn = screen.getByRole("button", { name: /overwrite file/i }) as HTMLButtonElement;
        expect(btn.disabled).toBe(false);
      },
      { timeout: 2_000 },
    );
    expect(screen.getByText(/target destination: person · disk revision: absent/i)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /overwrite file/i }));
    await waitFor(() => {
      expect(savedPayloads).toHaveLength(2);
    });
    expect(savedPayloads[1]?.place).toEqual({ kind: "person" });
    expect(savedPayloads[1]?.expected).toEqual({ kind: "absent" });
  });

  it("never marks other_project deleted from unqualified not_found, preserves manual destination on background fallback, and evicts alternate cache on clean deletion", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let scenario: "beta_to_missing_unqualified" | "background_fallback" | "clean_delete_evict" =
      "beta_to_missing_unqualified";
    let fallbackToPersonal = false;
    let projectDeleted = false;

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: ["beta=/tmp/beta"] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        const place = (params as { place?: { kind?: string } } | undefined)?.place;
        if (scenario === "beta_to_missing_unqualified") {
          if (place?.kind === "other_project") {
            return {
              name: "fragua",
              place: { kind: "other_project", project: "beta" },
              revision: "rev-beta-1",
              source: "version: 1\ndescription: Beta\nnodes:\n  plan:\n    kind: gate\n",
              gates: {},
              inputs: [],
            } as never;
          }
          throw new YuntaRpcError({
            code: "not_found",
            rule: "not_found",
            data: { entity: "workflow", id: "fragua" },
            problem: "workflow `fragua` was not found",
            fix: "verify `workflow` identifier `fragua` exists",
          });
        }
        if (scenario === "background_fallback") {
          return fallbackToPersonal
            ? ({
                name: "fragua",
                place: { kind: "person" },
                revision: "rev-person-1",
                source: "version: 1\ndescription: Personal\nnodes:\n  plan:\n    kind: gate\n",
                gates: {},
                inputs: [],
              } as never)
            : ({
                name: "fragua",
                place: { kind: "project" },
                revision: "rev-proj-1",
                source: "version: 1\ndescription: Project\nnodes:\n  plan:\n    kind: gate\n",
                gates: {},
                inputs: [],
              } as never);
        }
        if (projectDeleted) {
          throw new YuntaRpcError({
            code: "not_found",
            rule: "not_found",
            data: { entity: "workflow", id: "fragua" },
            problem: "workflow `fragua` was not found",
            fix: "verify `workflow` identifier `fragua` exists",
          });
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-1",
          source: "version: 1\ndescription: Project\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.usage") return NEVER_RAN as never;
      return {} as never;
    });

    // 1. With activeProject = "beta", edited other:beta -> missing unqualified URL must NOT mark beta absent or evict beta cache.
    const qc1 = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const viewA = renderStudio("fragua", { place: "other:beta" }, qc1, "beta");
    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
        "other:beta",
      );
    });
    fireEvent.click(screen.getByRole("button", { name: /add node/i }));
    fireEvent.change(screen.getByLabelText("New node id"), { target: { value: "beta-edit" } });
    fireEvent.click(screen.getByRole("button", { name: /insert agent node/i }));

    await act(async () => {
      await viewA.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: {},
      });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.getByText(/rev absent/i)).toBeTruthy();
    });
    // Conflict and save destination must target default project (NEVER other:beta).
    expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe("project");
    viewA.unmount();

    // 2. Manual destination selection (other:beta) survives a background unqualified project->person fallback.
    scenario = "background_fallback";
    const qc2 = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const viewB = renderStudio("fragua", {}, qc2);
    await waitFor(() => {
      expect(screen.getByLabelText("Save destination")).toBeTruthy();
    });
    fireEvent.change(screen.getByLabelText("Save destination"), {
      target: { value: "other:beta" },
    });
    expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
      "other:beta",
    );

    fallbackToPersonal = true;
    await act(async () => {
      await qc2.refetchQueries({ queryKey: ["workflowSource", "fragua"] });
      await Promise.resolve();
    });
    expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
      "other:beta",
    );
    viewB.unmount();

    // 3. Clean project-to-person fallback drops inactive project cache on route switch.
    const qc2b = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    fallbackToPersonal = false;
    const v2b = renderStudio("fragua", { place: "project" }, qc2b);
    await waitFor(() => {
      expect(qc2b.getQueryData(["workflowSource", "fragua", { kind: "project" }])).toBeDefined();
    });
    fallbackToPersonal = true;
    await act(async () => {
      await v2b.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: {},
      });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(qc2b.getQueryData(["workflowSource", "fragua", { kind: "project" }])).toBeUndefined();
    });
    v2b.unmount();

    // 4. Clean deletion on explicit ?place=project drops the inactive unqualified cache entry immediately.
    scenario = "clean_delete_evict";
    const qc3 = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const v3 = renderStudio("fragua", {}, qc3);
    await waitFor(() => {
      expect(qc3.getQueryData(["workflowSource", "fragua", null])).toBeDefined();
    });
    projectDeleted = true;
    await act(async () => {
      await v3.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: { place: "project" },
      });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(qc3.getQueryData(["workflowSource", "fragua", null])).toBeUndefined();
    });
    v3.unmount();

    // 5. Clean unqualified personal deletion keeps Save destination on `person` across re-renders,
    //    and a subsequent refresh resolving an existing project updates Save destination to `project`.
    let personalStage: "personal" | "missing" | "project_created" = "personal";
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        if (personalStage === "missing") {
          throw new YuntaRpcError({
            code: "not_found",
            rule: "not_found",
            data: { entity: "workflow", id: "fragua" },
            problem: "workflow `fragua` was not found",
            fix: "verify `workflow` identifier `fragua` exists",
          });
        }
        if (personalStage === "project_created") {
          return {
            name: "fragua",
            place: { kind: "project" },
            revision: "rev-proj-new",
            source: "version: 1\ndescription: New Project\nnodes:\n  plan:\n    kind: gate\n",
            gates: {},
            inputs: [],
          } as never;
        }
        return {
          name: "fragua",
          place: { kind: "person" },
          revision: "rev-person-1",
          source: "version: 1\ndescription: Personal\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      return {} as never;
    });
    const qc4 = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const v4 = renderStudio("fragua", {}, qc4);
    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe("person");
    });
    personalStage = "missing";
    await act(async () => {
      await qc4.refetchQueries({ queryKey: ["workflowSource", "fragua"] });
      await Promise.resolve();
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe("person");

    personalStage = "project_created";
    await act(async () => {
      await qc4.refetchQueries({ queryKey: ["workflowSource", "fragua"] });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
        "project",
      );
    });
    v4.unmount();

    // 6. Returning to an unqualified route always fetches live state from the daemon rather than
    //    hydrating stale personal data over a newly created project workflow.
    let projectExistsOnDisk = false;
    const v5Saved: Array<{ place?: unknown; expected?: unknown }> = [];
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: ["beta=/tmp/beta"] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        const place = (params as { place?: { kind?: string } } | undefined)?.place;
        if (place?.kind === "project" || projectExistsOnDisk) {
          return {
            name: "fragua",
            place: { kind: "project" },
            revision: "rev-proj-newer",
            source: "version: 1\ndescription: Newer Project\nnodes:\n  plan:\n    kind: gate\n",
            gates: {},
            inputs: [],
          } as never;
        }
        return {
          name: "fragua",
          place: { kind: "person" },
          revision: "rev-person-older",
          source: "version: 1\ndescription: Older Personal\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        const p = (params ?? {}) as { place?: unknown; expected?: unknown };
        v5Saved.push({ place: p.place, expected: p.expected });
        return { name: "fragua", place: p.place, revision: "rev-proj-saved" } as never;
      }
      return {} as never;
    });
    const qc5 = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const v5 = renderStudio("fragua", {}, qc5);
    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe("person");
    });
    projectExistsOnDisk = true;
    await act(async () => {
      await v5.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: { place: "project" },
      });
      await Promise.resolve();
    });
    await act(async () => {
      await v5.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: {},
      });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
        "project",
      );
    });
    fireEvent.click(screen.getByRole("tab", { name: /^yaml$/i }));
    await waitFor(() => {
      expect(document.body.textContent).toContain("Newer Project");
    });
    expect(document.body.textContent).not.toContain("Older Personal");
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(v5Saved).toHaveLength(1);
    });
    expect(v5Saved[0]?.place).toEqual({ kind: "project" });
    expect(v5Saved[0]?.expected).toEqual({ kind: "revision", sha256: "rev-proj-newer" });
    v5.unmount();

    // 7. Unmounting and switching routes clears inactive personal caches so reopening never resurrects deleted YAML.
    let personExists = true;
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: ["beta=/tmp/beta"] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        const place = (params as { place?: { kind?: string } } | undefined)?.place;
        if (place?.kind === "person" && personExists) {
          return {
            name: "fragua",
            place: { kind: "person" },
            revision: "rev-person-stale",
            source: "version: 1\ndescription: Stale Personal\nnodes:\n  plan:\n    kind: gate\n",
            gates: {},
            inputs: [],
          } as never;
        }
        throw new YuntaRpcError({
          code: "not_found",
          rule: "not_found",
          data: { entity: "workflow", id: "fragua" },
          problem: "workflow `fragua` was not found",
          fix: "verify `workflow` identifier `fragua` exists",
        });
      }
      return {} as never;
    });
    const qc7 = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const v7 = renderStudio("fragua", { place: "person" }, qc7);
    await waitFor(() => {
      expect(qc7.getQueryData(["workflowSource", "fragua", { kind: "person" }])).toBeDefined();
    });
    await act(async () => {
      await v7.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: { place: "project" },
      });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
        "project",
      );
    });
    personExists = false;
    await act(async () => {
      await v7.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: {},
      });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(qc7.getQueryData(["workflowSource", "fragua", { kind: "person" }])).toBeUndefined();
    });
    v7.unmount();

    // 8. Clean deletion preserves an explicitly selected manual destination (`other:beta`) even across subsequent project creation.
    let stage8: "personal" | "deleted" | "project_created" = "personal";
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: ["beta=/tmp/beta"] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        if (stage8 === "deleted") {
          throw new YuntaRpcError({
            code: "not_found",
            rule: "not_found",
            data: { entity: "workflow", id: "fragua" },
            problem: "workflow `fragua` was not found",
            fix: "verify `workflow` identifier `fragua` exists",
          });
        }
        if (stage8 === "project_created") {
          return {
            name: "fragua",
            place: { kind: "project" },
            revision: "rev-proj-created",
            source: "version: 1\ndescription: Created Project\nnodes:\n  plan:\n    kind: gate\n",
            gates: {},
            inputs: [],
          } as never;
        }
        return {
          name: "fragua",
          place: { kind: "person" },
          revision: "rev-person-1",
          source: "version: 1\ndescription: Personal\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      return {} as never;
    });
    const qc8 = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", {}, qc8);
    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe("person");
    });
    fireEvent.change(screen.getByLabelText("Save destination"), {
      target: { value: "other:beta" },
    });
    stage8 = "deleted";
    await act(async () => {
      await qc8.refetchQueries({ queryKey: ["workflowSource", "fragua"] });
      await Promise.resolve();
    });
    expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
      "other:beta",
    );
    stage8 = "project_created";
    await act(async () => {
      await qc8.refetchQueries({ queryKey: ["workflowSource", "fragua"] });
      await Promise.resolve();
    });
    expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
      "other:beta",
    );
  });

  it("fetches fresh revisions on route switches, preserves manual destination across template switches, and clears inactive caches during unrelated conflicts", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    // 1. Navigating between unqualified and explicit project fetches fresh live rev-proj-B instead of stale rev-proj-A.
    let currentDiskRev = "rev-proj-A";
    const savedRevs: Array<unknown> = [];
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: ["beta=/tmp/beta"] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: currentDiskRev,
          source: `version: 1\ndescription: ${currentDiskRev}\nnodes:\n  plan:\n    kind: gate\n`,
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        savedRevs.push((params as { expected?: unknown } | undefined)?.expected);
        return { name: "fragua", place: { kind: "project" }, revision: "rev-proj-C" } as never;
      }
      if (method === "workflow.usage") return NEVER_RAN as never;
      return {} as never;
    });
    const qc1 = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const viewA = renderStudio("fragua", {}, qc1);
    await waitFor(() => {
      expect(qc1.getQueryData(["workflowSource", "fragua", null])).toBeDefined();
    });
    currentDiskRev = "rev-proj-B";
    await act(async () => {
      await viewA.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: { place: "project" },
      });
      await Promise.resolve();
    });
    await act(async () => {
      await viewA.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: {},
      });
      await Promise.resolve();
    });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(savedRevs).toHaveLength(1);
    });
    expect(savedRevs[0]).toEqual({ kind: "revision", sha256: "rev-proj-B" });
    viewA.unmount();

    // 2. Missing ?place=project -> missing unqualified -> select other:beta -> project created -> keeps other:beta.
    let created = false;
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: ["beta=/tmp/beta"] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        if (!created) {
          throw new YuntaRpcError({
            code: "not_found",
            rule: "not_found",
            data: { entity: "workflow", id: "fragua" },
            problem: "workflow `fragua` was not found",
            fix: "verify `workflow` identifier `fragua` exists",
          });
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-new",
          source: "version: 1\ndescription: Created\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      return {} as never;
    });
    const qc2 = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const viewB = renderStudio("fragua", { place: "project" }, qc2);
    await waitFor(() => {
      expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
        "project",
      );
    });
    await act(async () => {
      await viewB.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: {},
      });
      await Promise.resolve();
    });
    fireEvent.change(screen.getByLabelText("Save destination"), {
      target: { value: "other:beta" },
    });
    created = true;
    await act(async () => {
      await qc2.refetchQueries({ queryKey: ["workflowSource", "fragua"] });
      await Promise.resolve();
    });
    expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
      "other:beta",
    );
    viewB.unmount();

    // 3. Active other:beta conflict + fresh unqualified not_found evicts local project & person caches while keeping beta conflict.
    let localDeleted = false;
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: ["beta=/tmp/beta"] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        const place = (params as { place?: { kind?: string } } | undefined)?.place;
        if (localDeleted) {
          throw new YuntaRpcError({
            code: "not_found",
            rule: "not_found",
            data: { entity: "workflow", id: "fragua" },
            problem: "workflow `fragua` was not found",
            fix: "verify `workflow` identifier `fragua` exists",
          });
        }
        return {
          name: "fragua",
          place: place ?? { kind: "project" },
          revision: "rev-local-1",
          source: "version: 1\ndescription: Local\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        throw new YuntaRpcError({
          code: "conflict",
          rule: "stale_revision",
          data: { found: "rev-beta-99" },
          problem: "Beta conflict.",
        });
      }
      return {} as never;
    });
    const qc3 = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const v3a = renderStudio("fragua", { place: "person" }, qc3);
    await waitFor(() => {
      expect(qc3.getQueryData(["workflowSource", "fragua", { kind: "person" }])).toBeDefined();
    });
    v3a.unmount();
    const v3b = renderStudio("fragua", { place: "project" }, qc3);
    await waitFor(() => {
      expect(qc3.getQueryData(["workflowSource", "fragua", { kind: "project" }])).toBeDefined();
    });
    v3b.unmount();

    renderStudio("fragua", {}, qc3);
    await waitFor(() => {
      expect(screen.getByLabelText("Save destination")).toBeTruthy();
    });
    fireEvent.change(screen.getByLabelText("Save destination"), {
      target: { value: "other:beta" },
    });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(screen.getByText(/rev rev-beta-9/i)).toBeTruthy();
    });

    localDeleted = true;
    await act(async () => {
      await qc3.refetchQueries({ queryKey: ["workflowSource", "fragua", null] });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(qc3.getQueryData(["workflowSource", "fragua", { kind: "project" }])).toBeUndefined();
      expect(qc3.getQueryData(["workflowSource", "fragua", { kind: "person" }])).toBeUndefined();
    });
    expect(screen.getByText(/rev rev-beta-9/i)).toBeTruthy();
    cleanup();

    // 4. Active other:beta conflict + fresh unqualified person fallback evicts project cache while preserving beta conflict.
    let fallbackPerson = false;
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: ["beta=/tmp/beta"] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        return fallbackPerson
          ? ({
              name: "fragua",
              place: { kind: "person" },
              revision: "rev-person-fallback",
              source: "version: 1\ndescription: Personal\nnodes:\n  plan:\n    kind: gate\n",
              gates: {},
              inputs: [],
            } as never)
          : ({
              name: "fragua",
              place: { kind: "project" },
              revision: "rev-proj-1",
              source: "version: 1\ndescription: Project\nnodes:\n  plan:\n    kind: gate\n",
              gates: {},
              inputs: [],
            } as never);
      }
      if (method === "workflow.save") {
        throw new YuntaRpcError({
          code: "conflict",
          rule: "stale_revision",
          data: { found: "rev-beta-77" },
          problem: "Beta conflict.",
        });
      }
      return {} as never;
    });
    const qc4 = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const v4a = renderStudio("fragua", { place: "project" }, qc4);
    await waitFor(() => {
      expect(qc4.getQueryData(["workflowSource", "fragua", { kind: "project" }])).toBeDefined();
    });
    v4a.unmount();

    const v4b = renderStudio("fragua", {}, qc4);
    await waitFor(() => {
      expect(screen.getByLabelText("Save destination")).toBeTruthy();
    });
    fireEvent.change(screen.getByLabelText("Save destination"), {
      target: { value: "other:beta" },
    });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(screen.getByText(/rev rev-beta-7/i)).toBeTruthy();
    });
    fallbackPerson = true;
    await act(async () => {
      await qc4.refetchQueries({ queryKey: ["workflowSource", "fragua", null] });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(qc4.getQueryData(["workflowSource", "fragua", { kind: "project" }])).toBeUndefined();
    });
    expect(screen.getByText(/rev rev-beta-7/i)).toBeTruthy();
    v4b.unmount();

    // 5. Dirty background deletion preserves manual save destination (`other:beta`).
    let projDeleted = false;
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: ["beta=/tmp/beta"] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        if (projDeleted) {
          throw new YuntaRpcError({
            code: "not_found",
            rule: "not_found",
            data: { entity: "workflow", id: "fragua" },
            problem: "workflow `fragua` was not found",
            fix: "verify `workflow` identifier `fragua` exists",
          });
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-1",
          source: "version: 1\ndescription: Project\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      return {} as never;
    });
    const qc5 = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", { place: "project" }, qc5);
    await waitFor(() => {
      expect(screen.getByLabelText("Save destination")).toBeTruthy();
    });
    fireEvent.change(screen.getByLabelText("Save destination"), {
      target: { value: "other:beta" },
    });
    fireEvent.click(screen.getByRole("button", { name: /add node/i }));
    fireEvent.change(screen.getByLabelText("New node id"), { target: { value: "dirty-step" } });
    fireEvent.click(screen.getByRole("button", { name: /insert agent node/i }));

    projDeleted = true;
    await act(async () => {
      await qc5.refetchQueries({ queryKey: ["workflowSource", "fragua"] });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.getByText(/rev absent/i)).toBeTruthy();
    });
    expect((screen.getByLabelText("Save destination") as HTMLSelectElement).value).toBe(
      "other:beta",
    );
  });

  it("surfaces workflow_draft_busy contention as a retryable save error rather than deletion", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let saveAttempts = 0;
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-1",
          source: "version: 1\ndescription: Project\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        saveAttempts += 1;
        if (saveAttempts === 1) {
          throw new YuntaRpcError({
            code: "conflict",
            rule: "workflow_draft_busy",
            data: { workflow: "fragua" },
            problem: "Another save is currently updating this workflow draft.",
            fix: "Retry shortly.",
          });
        }
        return { name: "fragua", place: { kind: "project" }, revision: "draft-pr#42" } as never;
      }
      if (method === "workflow.usage") return NEVER_RAN as never;
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^save$/i })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(
        screen.getByText(/another save is currently updating this workflow draft/i),
      ).toBeTruthy();
    });
    // Must NOT misclassify lock contention as deletion or disable normal Save.
    expect(screen.queryByText(/rev absent/i)).toBeNull();
    expect(screen.queryByRole("button", { name: /overwrite with my yaml/i })).toBeNull();
    expect((screen.getByRole("button", { name: /^save$/i }) as HTMLButtonElement).disabled).toBe(
      false,
    );
    expect(qc.getQueryData(["workflowSource", "fragua", { kind: "project" }])).toBeDefined();

    // Retrying normal Save succeeds directly.
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    await waitFor(() => {
      expect(screen.getByText(/saved to draft-pr#42/i)).toBeTruthy();
    });
  });

  it("evicts deleted cache at mutation level after unmount and surfaces transport errors on route switch", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let rejectSave!: (err: unknown) => void;
    const savePromise = new Promise((_, rej) => {
      rejectSave = rej;
    });

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: ["beta=/tmp/beta"] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        const place = (params as { place?: { kind?: string } } | undefined)?.place;
        if (place?.kind === "other_project") {
          throw new YuntaRpcError({
            code: "refused",
            rule: "permission_denied",
            problem: "Access denied for beta project.",
          });
        }
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-proj-1",
          source: "version: 1\ndescription: Project\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        return (await savePromise) as never;
      }
      if (method === "workflow.usage") return NEVER_RAN as never;
      return {} as never;
    });

    // 1. Failed route switch surfaces ErrorBanner + Retry instead of retaining stale YAML silently.
    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const view = renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^save$/i })).toBeTruthy();
    });

    await act(async () => {
      await view.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: { place: "other:beta" },
      });
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(screen.getByText(/access denied for beta project/i)).toBeTruthy();
    });
    expect(screen.getByRole("button", { name: /retry/i })).toBeTruthy();

    // Return to project, start a save, then UNMOUNT Studio before found: null arrives.
    await act(async () => {
      await view.router.navigate({
        to: "/editor/$workflow",
        params: { workflow: "fragua" },
        search: { place: "project" },
      });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^save$/i })).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));
    view.unmount();

    await act(async () => {
      rejectSave(
        new YuntaRpcError({
          code: "conflict",
          rule: "stale_revision",
          data: { found: null },
          problem: "Deleted on disk after unmount.",
        }),
      );
      await Promise.resolve();
    });

    // Mutation-level onError evicted the deleted project cache even though Studio unmounted.
    expect(qc.getQueryData(["workflowSource", "fragua", { kind: "project" }])).toBeUndefined();
  });

  it("reads live query update count on deferred deletion conflict so pre-conflict refetches do not overwrite absent", async () => {
    setDomainWasmEngineForTest(makeFakeEngine());
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);

    let rejectSave!: (err: unknown) => void;
    const savePromise = new Promise((_, rej) => {
      rejectSave = rej;
    });

    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "project.list") return { items: [] } as never;
      if (method === "run.list") return { items: [] } as never;
      if (method === "config.get") return SAMPLE_CONFIG as never;
      if (method === "workflow.check") return { ok: true, diagnostics: [] } as never;
      if (method === "workflow.get") {
        return {
          name: "fragua",
          place: { kind: "project" },
          revision: "rev-original-A",
          source: "version: 1\ndescription: Initial\nnodes:\n  plan:\n    kind: gate\n",
          gates: {},
          inputs: [],
        } as never;
      }
      if (method === "workflow.save") {
        return (await savePromise) as never;
      }
      if (method === "workflow.usage") return NEVER_RAN as never;
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderStudio("fragua", { place: "project" }, qc);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^save$/i })).toBeTruthy();
    });

    // Trigger deferred save on the same destination (`project`).
    fireEvent.click(screen.getByRole("button", { name: /^save$/i }));

    // A background refetch returns the old revision BEFORE workflow.save rejects with found: null.
    await qc.refetchQueries({ queryKey: ["workflowSource"] });

    // Now the deferred save rejects with a deletion conflict (`found: null`).
    rejectSave(
      new YuntaRpcError({
        code: "conflict",
        rule: "stale_revision",
        data: { found: null },
        problem: "Workflow file was deleted on disk.",
      }),
    );

    await waitFor(() => {
      expect(screen.getByText(/rev absent/i)).toBeTruthy();
    });

    // Open Overwrite modal -> must show absent (not overwritten by the earlier refetch).
    fireEvent.click(screen.getByRole("button", { name: /overwrite with my yaml/i }));
    await waitFor(
      () => {
        const btn = screen.getByRole("button", { name: /overwrite file/i }) as HTMLButtonElement;
        expect(btn.disabled).toBe(false);
      },
      { timeout: 2_000 },
    );
    expect(screen.getByText(/disk revision: absent/i)).toBeTruthy();

    // A genuinely post-conflict refetch restoring rev-original-A MUST still invalidate the modal.
    await qc.refetchQueries({ queryKey: ["workflowSource"] });
    await waitFor(() => {
      expect(
        screen.getByText(/underlying state changed while this confirmation was open/i),
      ).toBeTruthy();
    });
    expect(screen.getByText(/disk revision: rev-original-A/i)).toBeTruthy();
    expect(
      (screen.getByRole("button", { name: /overwrite file/i }) as HTMLButtonElement).disabled,
    ).toBe(true);
  });
});
