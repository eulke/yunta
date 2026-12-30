// @vitest-environment jsdom
import { focusManager, QueryClient, QueryClientProvider } from "@tanstack/react-query";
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
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type { DeliveryEditor, PullRequestDelivery } from "../../protocol/generated";
import { queryKeys } from "../../protocol/queries";
import { PullRequestSettings } from "./PullRequestSettings";

const forge = { name: "forge", title: "Forge" };
const hub = { name: "hub", title: "Hub" };
const account = { kind: "connected", account: "Acme engineering" } as const;
const editor: DeliveryEditor = {
  organization: "acme",
  revision: "revision-1",
  choices: [
    { provider: forge, connection: account },
    { provider: hub, connection: { kind: "unlinked" } },
  ],
  projects: ["app", "api"],
  open_runs: [{ project: "api", run_id: "01JRUN0000000000000000STOP", number: 72 }],
};
const linked: PullRequestDelivery = {
  project: "app",
  owner: { kind: "organization", name: "Acme" },
  repository: "acme/shop",
  provider: forge,
  source: "automatic",
  connection: account,
  editor,
};

afterEach(() => {
  cleanup();
  focusManager.setFocused(undefined);
  window.localStorage.clear();
  vi.restoreAllMocks();
});

function Project() {
  const { setActiveProject } = useActiveProject();
  return (
    <>
      <button type="button" onClick={() => setActiveProject("other")}>
        Switch project
      </button>
      <PullRequestSettings />
    </>
  );
}

function start(view: PullRequestDelivery, onSave?: () => PullRequestDelivery) {
  window.localStorage.setItem("yunta.web.activeProject", view.project);
  let current = view;
  const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
    if (method === "connector.delivery") {
      if ("project" in params && params.project === "other") {
        return {
          ...linked,
          project: "other",
          owner: { kind: "personal" },
          provider: hub,
          editor: null,
          connection: { kind: "connected" },
        } as never;
      }
      return current as never;
    }
    if (method === "connector.set_delivery" && onSave) {
      current = onSave();
      return { ok: true } as never;
    }
    throw new Error(`Unexpected request for ${method}`);
  });
  const root = createRootRoute({ component: Project });
  const settings = createRoute({ getParentRoute: () => root, path: "/settings/$scope" });
  const run = createRoute({ getParentRoute: () => root, path: "/runs/$runId" });
  const router = createRouter({
    routeTree: root.addChildren([settings, run]),
    history: createMemoryHistory({ initialEntries: ["/"] }),
  });
  const qc = new QueryClient({
    defaultOptions: { queries: { retry: false, refetchOnWindowFocus: false } },
  });
  render(
    <QueryClientProvider client={qc}>
      <ActiveProjectProvider>
        <RouterProvider router={router} />
      </ActiveProjectProvider>
    </QueryClientProvider>,
  );
  return {
    call,
    updateOnHost(next: PullRequestDelivery) {
      current = next;
    },
    refresh(next: PullRequestDelivery) {
      current = next;
      return qc.invalidateQueries({ queryKey: queryKeys.pullRequestDelivery });
    },
  };
}

async function picker(button = "Change provider") {
  fireEvent.click(await screen.findByRole("button", { name: button }));
  return within(await screen.findByRole("dialog"));
}

describe("Pull request settings", () => {
  it("previews project, account and run impact and sends only the reviewed choice", async () => {
    const { call } = start(linked, () => ({
      ...linked,
      source: "selected",
      provider: hub,
      connection: { kind: "unlinked" },
      editor: { ...editor, revision: "revision-2" },
    }));
    expect(await screen.findByText(/Acme manages this setting/)).toBeTruthy();
    expect(screen.getByText("Acme engineering")).toBeTruthy();
    expect(screen.getByRole("link", { name: "Project connections" }).getAttribute("href")).toBe(
      "/settings/project",
    );
    const dialog = await picker();
    expect(dialog.getByText("app, api")).toBeTruthy();
    expect(dialog.getByText(/No authorized link for acme\/shop/)).toBeTruthy();
    expect(dialog.getByText(/api #72/).getAttribute("href")).toBe(
      "/runs/01JRUN0000000000000000STOP",
    );
    fireEvent.click(dialog.getByRole("radio", { name: /^Hub/ }));
    const save = dialog.getByRole("button", { name: "Save provider" });
    await waitFor(() => expect(save.hasAttribute("disabled")).toBe(false));
    fireEvent.click(save);
    await screen.findByText("Pull request settings saved.");
    expect(call).toHaveBeenCalledWith("connector.set_delivery", {
      project: "app",
      expected: editor.revision,
      choice: { kind: "use", provider: "hub" },
    });
    expect(screen.getByText(/No authorized connection matches/)).toBeTruthy();
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("invalidates an open review when a different administrator changes the selection", async () => {
    const { call, refresh } = start(linked);
    const dialog = await picker();
    fireEvent.click(dialog.getByRole("radio", { name: /^Off/ }));
    await refresh({ ...linked, editor: { ...editor, revision: "new-owner" } });
    await dialog.findByText(/underlying state changed/);
    expect(
      (dialog.getByRole("radio", { name: /^Hub/ }) as HTMLInputElement).matches(":disabled"),
    ).toBe(true);
    const off = dialog.getByRole("button", { name: "Turn off" });
    expect(off.hasAttribute("disabled")).toBe(true);
    fireEvent.click(off);
    expect(call.mock.calls.some(([m]) => m === "connector.set_delivery")).toBe(false);
  });

  it("rechecks the Git remote and account on return from another application", async () => {
    const { updateOnHost } = start(linked);
    expect(await screen.findByText("acme/shop")).toBeTruthy();
    focusManager.setFocused(false);
    updateOnHost({
      ...linked,
      repository: "acme/tools",
      connection: { kind: "unlinked" },
      editor: { ...editor, revision: "new-remote" },
    });
    focusManager.setFocused(true);
    expect(await screen.findByText("acme/tools")).toBeTruthy();
    expect(screen.queryByText("Acme engineering")).toBeNull();
    expect(screen.queryByText("Connected")).toBeNull();
  });

  it("drops a pending choice and old account on a project switch", async () => {
    const { call } = start(linked);
    const change = await screen.findByRole("button", { name: "Switch project" });
    const dialog = await picker();
    fireEvent.click(dialog.getByRole("radio", { name: /^Off/ }));
    fireEvent.click(change);
    expect(await screen.findByText("Hub")).toBeTruthy();
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(screen.queryByText("Acme engineering")).toBeNull();
    expect(call.mock.calls.some(([m]) => m === "connector.set_delivery")).toBe(false);
  });

  it("shows members the active repository without editing or account links", async () => {
    start({ ...linked, editor: null, connection: { kind: "connected" } });
    const panel = within(await screen.findByRole("region", { name: "Pull request provider" }));
    expect(panel.getByText("acme/shop")).toBeTruthy();
    expect(panel.getByText("Connected")).toBeTruthy();
    expect(panel.queryByRole("button")).toBeNull();
    expect(panel.queryByRole("link")).toBeNull();
  });

  it("does not invite the user to enter a repository when Git has no usable remote", async () => {
    start({
      ...linked,
      source: "unset",
      provider: null,
      repository: null,
      connection: { kind: "no_repository" },
      editor: { ...editor, choices: [] },
    });
    const panel = within(await screen.findByRole("region", { name: "Pull request provider" }));
    expect(panel.getByText("No repository detected")).toBeTruthy();
    expect(panel.getByText(/has a Git remote/)).toBeTruthy();
    expect(panel.queryByRole("textbox")).toBeNull();
    expect(panel.getByRole("link", { name: "Set up project links" }).getAttribute("href")).toBe(
      "/settings/project",
    );
  });

  it("asks the owner to choose when several authorized providers exist", async () => {
    start({ ...linked, source: "unset", provider: null, connection: { kind: "unlinked" } });
    expect(await screen.findByText("No provider selected")).toBeTruthy();
    const dialog = await picker("Choose provider");
    expect(dialog.getAllByRole("radio")).toHaveLength(3);
    expect(dialog.queryAllByRole("radio", { checked: true })).toHaveLength(0);
    expect(dialog.getByRole("button", { name: "Save provider" }).hasAttribute("disabled")).toBe(
      true,
    );
  });

  it.each([
    ["trusted", /host configuration sets/],
    ["trusted_disabled", /host configuration turns off/],
    ["project_disabled", /project turns off/],
  ] as const)("explains the %s lock in place", async (source, note) => {
    start({ ...linked, source });
    const panel = within(await screen.findByRole("region", { name: "Pull request provider" }));
    expect(panel.getByText(note)).toBeTruthy();
    expect(panel.queryByRole("button")).toBeNull();
  });

  it("keeps the dialog open after a failed save and gives a reason", async () => {
    start(linked, () => {
      throw new YuntaRpcError({ code: "refused", problem: "This connection needs approval." });
    });
    const dialog = await picker();
    fireEvent.click(dialog.getByRole("radio", { name: /^Off/ }));
    const off = dialog.getByRole("button", { name: "Turn off" });
    await waitFor(() => expect(off.hasAttribute("disabled")).toBe(false));
    fireEvent.click(off);
    await dialog.findByText("This connection needs approval.");
    expect(screen.queryByText("Pull request settings saved.")).toBeNull();
  });
});
