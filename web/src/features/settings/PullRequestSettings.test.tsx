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
import type {
  DeliveryEditor,
  DeliveryProviderSettings,
  PullRequestDelivery,
  SettingsGroup,
} from "../../protocol/generated";
import { queryKeys } from "../../protocol/queries";
import { ProjectDelivery } from "./ProjectDelivery";
import { PullRequestSettings } from "./PullRequestSettings";

const forge = { name: "forge", title: "Forge" };
const hub = { name: "hub", title: "Hub" };
const account = { kind: "connected", account: "Acme engineering" } as const;
const group: SettingsGroup = {
  owner: { kind: "organization", id: "acme" },
  label: "Acme",
  projects: ["app", "api"],
  can_manage: true,
};
const control: DeliveryProviderSettings = {
  owner: group.owner,
  source: "selected",
  provider: forge,
  revision: "revision-1",
  choices: [forge, hub],
  projects: group.projects,
  open_runs: [{ project: "api", run_id: "01JRUN0000000000000000STOP", number: 72 }],
};
const editor: DeliveryEditor = {
  needs_connection: false,
  organization: "acme",
  revision: "revision-1",
  project: { accounts: [], requires_approval: false, granted: false },
};
const linked: PullRequestDelivery = {
  project: "app",
  owner: { kind: "organization", name: "Acme" },
  repository: "acme/shop",
  provider: forge,
  source: "selected",
  connection: account,
  editor,
};

afterEach(() => {
  cleanup();
  focusManager.setFocused(undefined);
  window.localStorage.clear();
  vi.restoreAllMocks();
});

function Project({ consent }: { consent: boolean }) {
  const { activeProject, setActiveProject } = useActiveProject();
  return (
    <>
      <button type="button" onClick={() => setActiveProject("other")}>
        Switch project
      </button>
      {consent ? (
        <ProjectDelivery project={activeProject ?? "default"} />
      ) : (
        <PullRequestSettings group={group} />
      )}
    </>
  );
}

function start<T extends PullRequestDelivery | DeliveryProviderSettings>(
  view: T,
  onSave?: () => PullRequestDelivery | DeliveryProviderSettings,
  consent = false,
) {
  if ("project" in view) window.localStorage.setItem("yunta.web.activeProject", view.project);
  let current: PullRequestDelivery | DeliveryProviderSettings = view;
  const write = consent ? "connector.set_delivery" : "connector.set_delivery_provider";
  const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
    if (!consent && method === "connector.delivery_provider") return current as never;
    if (consent && method === "connector.delivery") {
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
    if (method === write && onSave) {
      current = onSave();
      return { ok: true } as never;
    }
    throw new Error(`Unexpected request for ${method}`);
  });
  const root = createRootRoute({ component: () => <Project consent={consent} /> });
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
    refresh(next: PullRequestDelivery | DeliveryProviderSettings) {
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
  it("reviews shared impact without asking for a checkout or changing project consent", async () => {
    const { call } = start(control, () => ({ ...control, provider: hub, revision: "revision-2" }));
    const dialog = await picker();
    expect(dialog.getByText("All projects in Acme")).toBeTruthy();
    expect(dialog.getByText("app, api")).toBeTruthy();
    expect(dialog.getByText(/api #72/).getAttribute("href")).toBe(
      "/runs/01JRUN0000000000000000STOP",
    );
    fireEvent.click(dialog.getByRole("radio", { name: /^Hub/ }));
    const save = dialog.getByRole("button", { name: "Save provider" });
    await waitFor(() => expect(save.hasAttribute("disabled")).toBe(false));
    fireEvent.click(save);
    await screen.findByText("Pull request settings saved.");
    expect(call).toHaveBeenCalledWith("connector.set_delivery_provider", {
      owner: group.owner,
      expected: control.revision,
      choice: { kind: "use", provider: "hub" },
    });
    expect(call.mock.calls.every(([method]) => method.endsWith("delivery_provider"))).toBe(true);
    expect(screen.getByText("Hub")).toBeTruthy();
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("invalidates a review when the affected projects change", async () => {
    const { call, refresh } = start(control);
    const dialog = await picker();
    fireEvent.click(dialog.getByRole("radio", { name: /^Off/ }));
    await refresh({ ...control, projects: ["app"], revision: "changed" });
    await dialog.findByText(/underlying state changed/);
    expect(dialog.getByRole("radio", { name: /Hub/ }).matches(":disabled")).toBe(true);
    const off = dialog.getByRole("button", { name: "Turn off" });
    expect(off.hasAttribute("disabled")).toBe(true);
    fireEvent.click(off);
    expect(call.mock.calls.some(([name]) => name === "connector.set_delivery_provider")).toBe(
      false,
    );
  });

  it("rechecks the Git remote and account on return from another application", async () => {
    const { updateOnHost } = start(linked, undefined, true);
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
    expect(screen.queryByText("Enabled")).toBeNull();
  });

  it("keeps a provider review independent of the active project", async () => {
    const { call } = start(control);
    const change = await screen.findByRole("button", { name: "Switch project" });
    const dialog = await picker();
    fireEvent.click(dialog.getByRole("radio", { name: /^Off/ }));
    fireEvent.click(change);
    expect(dialog.getByText("All projects in Acme")).toBeTruthy();
    expect(call.mock.calls.every(([, p]) => p && "owner" in p && !("project" in p))).toBe(true);
  });

  it("sends an empty organization to Connectors, without asking for a repository", async () => {
    start({ ...control, source: "unset", provider: null, projects: [], choices: [] });
    expect(await screen.findByRole("link", { name: "Connect an account" })).toBeTruthy();
    expect(screen.queryByRole("textbox")).toBeNull();
  });

  it("explains a missing Git remote on the project", async () => {
    start({ ...linked, repository: null, connection: { kind: "no_repository" } }, undefined, true);
    expect(await screen.findByText(/Add a Git remote/)).toBeTruthy();
    expect(screen.queryByRole("textbox")).toBeNull();
  });

  it("asks the owner to choose when several authorized providers exist", async () => {
    start({ ...control, source: "unset", provider: null });
    expect(await screen.findByText("No provider selected")).toBeTruthy();
    const dialog = await picker("Choose provider");
    expect(dialog.getAllByRole("radio")).toHaveLength(3);
    expect(dialog.queryAllByRole("radio", { checked: true })).toHaveLength(0);
    expect(dialog.getByRole("button", { name: "Save provider" }).hasAttribute("disabled")).toBe(
      true,
    );
  });

  it.each(["disabled", "trusted_disabled"] as const)(
    "keeps project permissions reachable while publication is %s",
    async (source) => {
      start({ ...control, source, provider: null });
      const access = await screen.findByRole("link", { name: "Manage project access" });
      expect(access.getAttribute("href")).toBe("/settings/projects?owner=organization%3Aacme");
    },
  );

  it.each([
    ["trusted", /host configuration controls/],
    ["trusted_disabled", /host configuration controls/],
  ] as const)("explains the %s lock in place", async (source, note) => {
    start({ ...control, source });
    const panel = within(await screen.findByRole("region", { name: "Pull requests" }));
    expect(panel.getByText(note)).toBeTruthy();
    expect(panel.queryByRole("button")).toBeNull();
  });

  it("keeps the dialog open after a failed save and gives a reason", async () => {
    start(control, () => {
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

const option = { account: "Acme engineering", connection: "app-installation" };
const proposed = {
  accounts: [option],
  granted: false,
  requires_approval: false,
};
const suggestion: PullRequestDelivery = {
  ...linked,
  provider: forge,
  source: "selected",
  connection: { kind: "available" },
  editor: { ...editor, project: proposed },
};
const enabled: PullRequestDelivery = {
  ...linked,
  editor: { ...editor, project: { ...proposed, granted: true } },
};

describe("Project pull requests", () => {
  it.each([
    [true, "Connect an account", "connectors"],
    [false, "Choose provider", "delivery"],
  ] as const)(
    "uses the authorized provider list to route setup, missing connection %s",
    async (missing, action, destination) => {
      start(
        {
          ...linked,
          source: "unset",
          provider: null,
          connection: { kind: "unlinked" },
          editor: { ...editor, needs_connection: missing },
        },
        undefined,
        true,
      );
      const link = await screen.findByRole("link", { name: action });
      expect(link.getAttribute("href")).toContain(
        `/settings/${destination}?owner=organization%3Aacme`,
      );
      expect(screen.queryByRole("button", { name: "Enable pull requests" })).toBeNull();
    },
  );
  it("confirms a single matching account with the remote and scope before granting access", async () => {
    const { call } = start(suggestion, () => enabled, true);
    const dialog = await picker("Enable pull requests");
    expect(dialog.getByText("acme/shop")).toBeTruthy();
    expect(dialog.getByText("Acme engineering")).toBeTruthy();
    expect(dialog.queryByText(/becomes the pull request provider/)).toBeNull();
    expect(call.mock.calls.every(([method]) => method === "connector.delivery")).toBe(true);
    const enable = dialog.getByRole("button", { name: "Enable pull requests" });
    await waitFor(() => expect(enable.hasAttribute("disabled")).toBe(false));
    fireEvent.click(enable);
    await screen.findByRole("button", { name: "Disable pull requests" });
    expect(call).toHaveBeenCalledWith("connector.set_delivery", {
      expected: editor.revision,
      project: "app",
      choice: { kind: "enable_project", connection: option.connection },
    });
    expect(call.mock.calls.some(([name]) => name === "connector.set_project_sources")).toBe(false);
  });

  it("requires an account choice and invalidates it when the checkout changes", async () => {
    const accounts = [option, { account: "Acme releases", connection: "releases" }];
    const { call, refresh } = start(
      {
        ...linked,
        source: "trusted",
        connection: { kind: "ambiguous" },
        editor: { ...editor, project: { ...proposed, accounts } },
      },
      undefined,
      true,
    );
    const dialog = await picker("Choose account");
    expect(dialog.queryByRole("radio", { checked: true })).toBeNull();
    const confirm = dialog.getByRole("button", { name: "Enable pull requests" });
    fireEvent.click(dialog.getByRole("radio", { name: /Acme releases/ }));
    await waitFor(() => expect(confirm.hasAttribute("disabled")).toBe(false));
    await refresh({
      ...suggestion,
      repository: "acme/other",
      editor: { ...editor, project: proposed, revision: "new" },
    });
    expect(await dialog.findByRole("alert")).toBeTruthy();
    expect(confirm.hasAttribute("disabled")).toBe(true);
    fireEvent.click(confirm);
    expect(call.mock.calls.some(([m]) => m === "connector.set_delivery")).toBe(false);
  });

  it("keeps saved access distinct from authorizing a different provider", async () => {
    start({ ...suggestion, editor: enabled.editor }, undefined, true);
    await screen.findByRole("button", { name: "Remove saved access" });
    expect(screen.queryByRole("button", { name: "Disable pull requests" })).toBeNull();
    const dialog = await picker("Enable pull requests");
    expect(dialog.getByText(/Other providers keep their permissions/)).toBeTruthy();
  });

  it("permits withdrawal even after losing the Git match and limits the edit to this project", async () => {
    const { call } = start(
      { ...enabled, repository: null, connection: { kind: "no_repository" } },
      () => suggestion,
      true,
    );
    const dialog = await picker("Remove saved access");
    expect(dialog.getByText(/all providers/)).toBeTruthy();
    expect(dialog.queryByText(/Forge/)).toBeNull();
    const button = dialog.getByRole("button", { name: "Remove saved access" });
    await waitFor(() => expect(button.hasAttribute("disabled")).toBe(false));
    fireEvent.click(button);
    await screen.findByRole("button", { name: "Enable pull requests" });
    expect(call).toHaveBeenCalledWith("connector.set_delivery", {
      expected: editor.revision,
      project: "app",
      choice: { kind: "disable_project" },
    });
  });

  it("keeps pending approval distinct from permission to publish", async () => {
    start({ ...enabled, connection: { kind: "pending_approval" } }, undefined, true);
    expect(await screen.findByText("Awaiting approval")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Enable pull requests" })).toBeNull();
    expect(screen.getByRole("button", { name: "Withdraw request" })).toBeTruthy();
  });

  it("sends managers to the right organization's setup and never asks for a repository", async () => {
    start(
      {
        ...suggestion,
        connection: { kind: "unlinked" },
        editor: { ...editor, project: { ...proposed, accounts: [] } },
      },
      undefined,
      true,
    );
    expect(
      (await screen.findByRole("link", { name: "Connect an account" })).getAttribute("href"),
    ).toBe("/settings/connectors?owner=organization%3Aacme");
    expect(screen.queryByRole("textbox")).toBeNull();
  });

  it("does not show managers' choices or account names to members", async () => {
    start({ ...suggestion, editor: null }, undefined, true);
    const region = within(await screen.findByRole("region", { name: "Pull requests" }));
    expect(region.queryByRole("button")).toBeNull();
    expect(region.queryByRole("link")).toBeNull();
    expect(region.queryByText(option.account)).toBeNull();
  });
});
