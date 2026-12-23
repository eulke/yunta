// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { setDomainWasmEngineForTest } from "../../lib/domainWasm";
import { ActiveProjectProvider } from "../../lib/project";
import { ThemeProvider } from "../../lib/theme";
import { yuntaClient } from "../../protocol/client";
import { PROTOCOL_VERSION } from "../../protocol/generated";
import { WorkflowsListPage } from "./WorkflowsListPage";

afterEach(() => {
  cleanup();
  window.localStorage.removeItem("yunta.web.workspaceProject");
  setDomainWasmEngineForTest(null);
  vi.restoreAllMocks();
});

function catalog(
  access: "read" | "run",
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } }),
) {
  window.localStorage.setItem(
    "yunta.web.workspaceProject",
    JSON.stringify({ activeWorkspace: "team", activeProject: "api" }),
  );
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
    role: "runner",
    actor_id: "alice",
  });
  const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
    if (method === "daemon.status") return { live_runs: 0, waiting_runs: 0 } as never;
    if (method === "workspace.list")
      return {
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
        ],
      } as never;
    if (method === "workflow.get") {
      const { place } = params as { place: { kind: string } };
      return {
        source: `description: ${place.kind}`,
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
    component: WorkflowsListPage,
  });
  const detail = createRoute({
    getParentRoute: () => root,
    path: "/editor/$workflow",
    component: () => null,
  });
  const router = createRouter({
    routeTree: root.addChildren([index, detail]),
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
    catalog("read", client);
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
    const field = screen.getByLabelText("Workflow name");
    fireEvent.change(field, { target: { value: "ship" } });
    expect(screen.getByRole("alert").textContent).toContain("already exists");
    fireEvent.change(field, { target: { value: "wrong_name" } });
    expect(screen.getByRole("alert").textContent).toContain("lowercase");
    fireEvent.change(field, { target: { value: "release-check" } });
    expect(screen.queryByRole("alert")).toBeNull();
  });
});
