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
import { afterEach, describe, expect, it, vi } from "vitest";
import { setDomainWasmEngineForTest } from "../../lib/domainWasm";
import { ActiveProjectProvider } from "../../lib/project";
import { ThemeProvider } from "../../lib/theme";
import { yuntaClient } from "../../protocol/client";
import { PROTOCOL_VERSION } from "../../protocol/generated";
import { type WorkflowCatalogSearch, WorkflowsListPage } from "./WorkflowsListPage";

afterEach(() => {
  cleanup();
  window.localStorage.removeItem("yunta.web.workspaceProject");
  setDomainWasmEngineForTest(null);
  vi.restoreAllMocks();
});

function catalog(
  access: "read" | "run",
  {
    client = new QueryClient({ defaultOptions: { queries: { retry: false } } }),
    search = {},
    installed = access === "run",
    role = "runner",
    canManage = role === "admin",
    acceptsExample = false,
    defaultProject = false,
    runs = [],
    preflight = async () => ({ ok: true, issues: [] }),
    start = async () => ({ id: "builder-run", revision: 1 }),
  }: {
    client?: QueryClient;
    search?: WorkflowCatalogSearch;
    installed?: boolean;
    role?: "admin" | "runner";
    canManage?: boolean;
    acceptsExample?: boolean;
    defaultProject?: boolean;
    runs?: unknown[];
    preflight?: () => Promise<unknown>;
    start?: () => Promise<unknown>;
  } = {},
) {
  if (!defaultProject) {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "team", activeProject: "api" }),
    );
  }
  setDomainWasmEngineForTest({
    parseAndCheckWorkflow: () => ({
      ok: true,
      diagnostics: [],
      graph: { nodes: [], edges: [], description: "Test" },
    }),
    applyWorkflowEdit: () => {
      throw new Error("A preview cannot change the source");
    },
    previewWorkspaceNaming: () => ({ ok: true }),
  });
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue({
    protocol_version: PROTOCOL_VERSION,
    server_version: "0.1.0",
    capabilities: ["web"],
    role,
    actor_id: "alice",
  });
  const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
    if (method === "daemon.status") return { live_runs: 0, waiting_runs: 0 } as never;
    if (method === "project.get") return { name: "default" } as never;
    if (method === "run.list") return { items: runs } as never;
    if (method === "run.preflight") return (await preflight()) as never;
    if (method === "run.start") return (await start()) as never;
    if (method === "pack.add") {
      installed = true;
      return { ok: true } as never;
    }
    if (method === "workspace.list")
      return {
        can_manage: canManage,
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
    if (method === "workflow.list")
      return {
        items: [
          {
            name: "ship",
            place: { kind: "project" },
            description: "Release changes",
            node_count: 1,
          },
          {
            name: "ship",
            place: { kind: "person" },
            description: "Run local checks",
            node_count: 2,
          },
          {
            name: "foreign",
            place: { kind: "other_project", project: "private" },
            description: "Private",
            node_count: 1,
          },
          { name: "tools/ship", place: { kind: "project" }, description: "Shared", node_count: 2 },
          ...(installed
            ? [
                {
                  name: "yunta/workflow-builder",
                  place: { kind: "project" },
                  description: "Build",
                  node_count: 3,
                  inputs: acceptsExample
                    ? [{ name: "example-run", kind: { type: "text" }, required: false }]
                    : [],
                },
              ]
            : []),
        ],
      } as never;
    if (method === "workflow.get") {
      const { place } = params as { place?: { kind: string } };
      return {
        source: `description: ${place?.kind ?? "pack"}`,
        place,
        revision: "abc",
        name: "ship",
        gates: {},
        inputs: [],
      } as never;
    }
    return { items: [] } as never;
  });
  const root = createRootRoute({});
  const index = createRoute({
    getParentRoute: () => root,
    path: "/editor",
    component: () => <WorkflowsListPage {...search} />,
  });
  const detail = createRoute({
    getParentRoute: () => root,
    path: "/editor/$workflow",
    component: () => null,
  });
  const run = createRoute({
    getParentRoute: () => root,
    path: "/runs/$runId",
    component: () => <p>Started {run.useParams().runId}</p>,
  });
  const router = createRouter({
    routeTree: root.addChildren([index, detail, run]),
    history: createMemoryHistory({ initialEntries: ["/editor"] }),
  });
  render(
    <ThemeProvider>
      <ActiveProjectProvider>
        <QueryClientProvider client={client}>
          <RouterProvider router={router} />
        </QueryClientProvider>
      </ActiveProjectProvider>
    </ThemeProvider>,
  );
  return call;
}

describe("Workflow catalog", () => {
  it("previews the right copy of a shared name and never fetches a pack from a secondary project", async () => {
    const call = catalog("read");
    fireEvent.click(await screen.findByRole("button", { name: "YAML" }));
    const source = (await screen.findByRole("textbox", {
      name: "Workflow source",
    })) as HTMLTextAreaElement;
    expect(source.readOnly).toBe(true);
    expect(source.value).toBe("description: other_project");
    expect(call).toHaveBeenCalledWith("workflow.get", {
      name: "ship",
      place: { kind: "other_project", project: "api" },
    });
    expect(screen.queryByRole("button", { name: "New workflow" })).toBeNull();
    fireEvent.change(screen.getByLabelText("Find a workflow"), {
      target: { value: "local checks" },
    });
    fireEvent.click(await screen.findByRole("button", { name: "YAML" }));
    expect((screen.getByLabelText("Workflow source") as HTMLTextAreaElement).value).toBe(
      "description: person",
    );
    fireEvent.change(screen.getByLabelText("Find a workflow"), { target: { value: "" } });
    fireEvent.click(screen.getByRole("button", { name: "Pack" }));
    expect(screen.queryByRole("region", { name: "Workflow preview" })).toBeNull();
    expect(screen.getByText(/Switch to the default project/)).toBeTruthy();
    expect(call).not.toHaveBeenCalledWith("workflow.get", { name: "tools/ship" });
  });

  it("only offers recent links for the same actor and accessible definitions in this project", async () => {
    const client = new QueryClient();
    client.setQueryData(
      ["recentWorkflows", "alice", "team", "api"],
      ["person:ship", "pack:tools/ship", "other:private:foreign", "other:api:deleted"],
    );
    client.setQueryData(["recentWorkflows", "bob", "team", "api"], ["other:api:ship"]);
    catalog("read", { client });
    fireEvent.click(await screen.findByRole("button", { name: "Recent" }));
    expect(
      screen.getByRole("link", { name: "Open ship in Studio · Personal" }).getAttribute("href"),
    ).toContain("place=person");
    expect(screen.queryByRole("link", { name: "Open ship in Studio · Project" })).toBeNull();
    expect(screen.queryByText(/tools\/ship|foreign|deleted/)).toBeNull();
  });

  it("checks a new workflow name against the project before opening a draft", async () => {
    catalog("run");
    fireEvent.click(await screen.findByRole("button", { name: "New workflow" }));
    fireEvent.click(await screen.findByRole("button", { name: "Start from scratch" }));
    const field = screen.getByLabelText("Workflow name");
    fireEvent.change(field, { target: { value: "ship" } });
    expect(screen.getByRole("alert").textContent).toContain("already exists");
    fireEvent.change(field, { target: { value: "wrong_name" } });
    expect(screen.getByRole("alert").textContent).toContain("lowercase");
    fireEvent.change(field, { target: { value: "release-check" } });
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("opens a task inline and returns keyboard focus to New workflow on Escape", async () => {
    catalog("run");
    const toggle = await screen.findByRole("button", { name: "New workflow" });
    fireEvent.click(toggle);
    const task = await screen.findByRole("textbox", { name: "What task do you repeat?" });
    expect(document.activeElement).toBe(task);
    expect(task.getAttribute("placeholder")).toContain("Run the project tests");
    expect(screen.getByRole("button", { name: "Start guided run" }).hasAttribute("disabled")).toBe(
      true,
    );
    fireEvent.keyDown(task, { key: "Escape" });
    expect(screen.queryByRole("textbox", { name: "What task do you repeat?" })).toBeNull();
    expect(document.activeElement).toBe(toggle);
  });

  it("checks the task in this project, shows the fix and retries an uncertain start once by key", async () => {
    const preflight = vi
      .fn()
      .mockResolvedValueOnce({
        ok: false,
        issues: [{ message: "No provider.", fix: "Connect a provider." }],
      })
      .mockResolvedValue({ ok: true, issues: [] });
    const start = vi
      .fn()
      .mockRejectedValueOnce(new Error("Lost reply"))
      .mockResolvedValue({ id: "builder-run", revision: 1 });
    const call = catalog("run", {
      search: { create: true },
      preflight,
      start,
      acceptsExample: true,
    });
    fireEvent.change(await screen.findByRole("textbox", { name: "What task do you repeat?" }), {
      target: { value: "  Check releases  " },
    });
    fireEvent.click(screen.getByRole("button", { name: "Start guided run" }));
    expect((await screen.findByRole("alert")).textContent).toContain("Connect a provider.");
    const request = {
      workflow: "yunta/workflow-builder",
      request: "Check releases",
      project: "api",
      workspace: "team",
    };
    expect(call).toHaveBeenCalledWith("run.preflight", { ...request, mode: "readiness" });
    expect(start).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await screen.findByText("Lost reply");
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await screen.findByText("Started builder-run");
    const starts = call.mock.calls
      .filter(([name]) => name === "run.start")
      .map(([, params]) => params);
    expect(starts).toEqual([
      { ...request, idempotency_key: expect.any(String), return_after_commit: true },
      starts[0],
    ]);
  });

  it("shares exactly the visible visits and option IDs of a finished run in this workspace and project", async () => {
    const source = {
      id: "source-run",
      workflow: "check-local",
      status: "finished",
      project: "api",
      target: { workspace: "team", project_id: "api" },
      request: "Private input",
      route: {
        nodes: [
          { path: "test", visits: 2 },
          { path: "skip", visits: 0 },
          { path: "review", visits: 2 },
        ],
      },
      decisions: [
        { node: "review", resolved_option: "check_again", notes: ["Private note"] },
        { node: "review", resolved_option: "accept" },
      ],
      sessions: [{ text: "Private chat" }],
      tasks: [{ output: "Private result" }],
    };
    const call = catalog("run", {
      runs: [
        source,
        { ...source, id: "other-run", status: "waiting" },
        { ...source, id: "other-project", target: { workspace: "team", project_id: "other" } },
        { ...source, id: "other-workspace", target: { workspace: "other", project_id: "api" } },
      ],
    });
    fireEvent.click(await screen.findByRole("button", { name: "New workflow" }));
    fireEvent.click(await screen.findByRole("button", { name: "Build from a run" }));
    const choice = await screen.findByRole("button", { name: /check-local.*source-run/ });
    expect(screen.queryByText(/Private|other-/)).toBeNull();
    fireEvent.click(choice);
    const route = await screen.findByLabelText("What the builder sees");
    expect(route.textContent).toMatch(
      /check-local.*source-run.*test.*2 visits.*review.*check_again.*accept/s,
    );
    expect(route.textContent).not.toMatch(/skip|Private/);
    fireEvent.change(screen.getByRole("textbox", { name: "What should change? (optional)" }), {
      target: { value: "Keep the review." },
    });
    fireEvent.click(screen.getByRole("button", { name: "Start guided run" }));
    await screen.findByText("Started builder-run");
    expect(call).toHaveBeenCalledWith("run.start", {
      workflow: "yunta/workflow-builder",
      workspace: "team",
      project: "api",
      request: `${route.textContent}\n\nKeep the review.`,
      idempotency_key: expect.any(String),
      return_after_commit: true,
    });
  });

  it("rejects an unavailable linked source and lets the user return to the task when no run qualifies", async () => {
    const call = catalog("run", { search: { fromRun: "other" } });
    await screen.findByText(/No finished runs/);
    fireEvent.click(screen.getByRole("button", { name: "Back to new workflow" }));
    await screen.findByRole("textbox", { name: "What task do you repeat?" });
    expect(call).not.toHaveBeenCalledWith("run.start", expect.anything());
  });

  it("passes the linked run ID to a builder that declares example-run without requiring extra text", async () => {
    const call = catalog("run", {
      defaultProject: true,
      acceptsExample: true,
      search: { fromRun: "run-1" },
      runs: [
        {
          id: "run-1",
          workflow: "test",
          status: "finished",
          route: { nodes: [{ path: "check", visits: 1 }] },
          decisions: [],
        },
      ],
    });
    const shared = await screen.findByLabelText("What the builder sees");
    expect(shared.textContent).toContain("run-1");
    expect(call).toHaveBeenCalledWith("run.list", { all: true, project: "default" });
    expect(call).not.toHaveBeenCalledWith("run.start", expect.anything());
    fireEvent.click(screen.getByRole("button", { name: "Start guided run" }));
    await screen.findByText("Started builder-run");
    const request = {
      workflow: "yunta/workflow-builder",
      request: shared.textContent,
      inputs: { "example-run": "run-1" },
    };
    expect(call).toHaveBeenCalledWith("run.preflight", { ...request, mode: "readiness" });
    expect(call).toHaveBeenCalledWith("run.start", {
      ...request,
      idempotency_key: expect.any(String),
      return_after_commit: true,
    });
  });

  it.each(["runner", "admin"] as const)(
    "offers the install command without operator access for %s",
    async (role) => {
      const runner = catalog("run", { installed: false, role, canManage: false });
      fireEvent.click(await screen.findByRole("button", { name: "New workflow" }));
      await screen.findByText("yunta pack add workflow-builder");
      expect(screen.queryByRole("button", { name: "Install Workflow Builder" })).toBeNull();
      expect(runner).not.toHaveBeenCalledWith("pack.add", expect.anything());
    },
  );

  it("installs the pack in the active project only on an operator's click", async () => {
    const call = catalog("run", { installed: false, role: "admin" });
    fireEvent.click(await screen.findByRole("button", { name: "New workflow" }));
    const install = await screen.findByRole("button", { name: "Install Workflow Builder" });
    expect(call).not.toHaveBeenCalledWith("pack.add", expect.anything());
    fireEvent.click(install);
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("pack.add", {
        source: "workflow-builder",
        global: false,
        project: "api",
      }),
    );
    await screen.findByRole("button", { name: "Start guided run" });
    expect(call).not.toHaveBeenCalledWith("run.start", expect.anything());
  });
});
