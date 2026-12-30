// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type { ProjectSources as View } from "../../protocol/generated";
import { ProjectSources } from "./ProjectSources";

const west = { workspace: "west", project: "shop" };
const east = { workspace: "east", project: "shop" };
const view: View = {
  can_connect: true,
  organization: "acme",
  requires_approval: false,
  targets: [west, east],
  accounts: [
    {
      connection: "yc-first",
      account: "Acme",
      revision: 8,
      provider: { name: "forge", title: "Forge" },
      state: "running",
      source: "repository",
      sources: "repositories",
      choices: Array.from({ length: 170 }, (_, i) => ({
        id: String(i),
        title: `acme/shop-${i}`,
        matches_remote: i === 150,
        linked: i === 169 ? [west] : i === 5 ? [east] : [],
      })),
    },
  ],
};

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

async function start(data: View, workspace: string | null = "west") {
  const rpc = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
    if (method === "connector.project_sources") return data as never;
    if (method === "connector.set_project_sources") return { ok: true } as never;
    throw new Error(`Unexpected request for ${method}`);
  });
  const root = createRootRoute({
    component: () => <ProjectSources project="shop" workspace={workspace} />,
  });
  const route = createRoute({ getParentRoute: () => root, path: "/settings/$scope" });
  const router = createRouter({
    routeTree: root.addChildren([route]),
    history: createMemoryHistory({ initialEntries: ["/settings/project"] }),
  });
  render(
    <QueryClientProvider client={new QueryClient()}>
      <RouterProvider router={router} />
    </QueryClientProvider>,
  );
  await screen.findByRole("heading", { name: "Project connections" });
  return rpc;
}

describe("connections for the active project", () => {
  it("sends only the chosen source IDs and one workspace-qualified destination", async () => {
    const rpc = await start(view);
    expect(screen.getByText("acme/shop-169")).toBeTruthy();
    expect(screen.queryByText("acme/shop-5")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Edit links" }));
    const picker = within(screen.getByRole("dialog"));
    expect(picker.getAllByRole("checkbox")[0]?.getAttribute("aria-label")).toBe("acme/shop-150");
    expect(picker.getByRole("checkbox", { name: "acme/shop-150", checked: false })).toBeTruthy();
    expect(picker.getByText("Git remote")).toBeTruthy();
    const find = picker.getByRole("searchbox");
    for (const name of ["ACME/SHOP-105", "shop-73"]) {
      fireEvent.change(find, { target: { value: name } });
      fireEvent.click(picker.getByRole("checkbox"));
    }
    fireEvent.click(picker.getByRole("button", { name: "Show selected (3)" }));
    expect(picker.getAllByRole("checkbox", { checked: true })).toHaveLength(3);
    expect(rpc).toHaveBeenCalledTimes(1);
    fireEvent.click(picker.getByRole("button", { name: "Save links" }));
    await screen.findByText("Links saved.");
    expect(rpc.mock.calls.filter(([method]) => method !== "connector.project_sources")).toEqual([
      [
        "connector.set_project_sources",
        {
          connection: "yc-first",
          revision: 8,
          target: west,
          sources: ["169", "105", "73"],
        },
      ],
    ]);
  });

  it("keeps workspaces separate and requires a choice outside a workspace", async () => {
    const rpc = await start(view, null);
    expect(screen.queryByRole("button", { name: "Edit links" })).toBeNull();
    fireEvent.change(screen.getByLabelText("Workspace for links"), { target: { value: "east" } });
    fireEvent.click(screen.getByRole("button", { name: "Edit links" }));
    const picker = within(screen.getByRole("dialog"));
    expect(picker.getByRole("checkbox", { name: "acme/shop-5", checked: true })).toBeTruthy();
    fireEvent.click(picker.getByRole("checkbox", { name: "acme/shop-5" }));
    fireEvent.click(picker.getByRole("button", { name: "Unlink all" }));
    await screen.findByText("Links saved.");
    expect(rpc).toHaveBeenCalledWith("connector.set_project_sources", {
      connection: "yc-first",
      revision: 8,
      target: east,
      sources: [],
    });
  });

  it("requires review of current links after another editor saves", async () => {
    const rpc = await start(view);
    fireEvent.click(screen.getByRole("button", { name: "Edit links" }));
    const picker = within(screen.getByRole("dialog"));
    fireEvent.click(picker.getByRole("checkbox", { name: "acme/shop-150" }));
    rpc
      .mockRejectedValueOnce(
        new YuntaRpcError({
          code: "conflict",
          rule: "connector_revision",
          problem: "Account changed.",
        }),
      )
      .mockResolvedValueOnce({
        ...view,
        accounts: view.accounts.map((a) => ({
          ...a,
          revision: 9,
          choices: a.choices.slice(0, 160),
        })),
      } as never);
    fireEvent.click(picker.getByRole("button", { name: "Save links" }));
    await picker.findByRole("alert");
    expect(picker.getByRole("button", { name: "Save links" }).hasAttribute("disabled")).toBe(true);
    fireEvent.click(picker.getByRole("button", { name: "Close" }));
    fireEvent.click(await screen.findByRole("button", { name: "Link repositories" }));
    expect(screen.queryByRole("checkbox", { checked: true })).toBeNull();
    expect(rpc.mock.calls.map(([method]) => method)).toEqual([
      "connector.project_sources",
      "connector.set_project_sources",
      "connector.project_sources",
    ]);
  });

  it("opens connector setup for the same organization when there is no account", async () => {
    await start({ ...view, accounts: [] });
    const link = screen.getByRole("link", { name: "Connect an account" });
    expect(link.getAttribute("href")).toBe("/settings/connectors?organization=acme");
  });

  it("keeps account setup away from members without connection management rights", async () => {
    await start({ ...view, can_connect: false, accounts: [] });
    expect(screen.queryByRole("link")).toBeNull();
    expect(screen.queryByRole("button")).toBeNull();
  });
});
