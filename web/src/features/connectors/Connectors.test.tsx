// @vitest-environment jsdom
// @vitest-environment-options {"url":"https://yunta.example.test/"}
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CONFIRM_ARM_DELAY_MS } from "../../lib/ui-helpers";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type {
  ConnectorDescription,
  ConnectorField,
  ConnectorListResult,
  ConnectorScope,
  ConnectorSettings,
  ConnectorSource,
  ConnectorTarget,
  ConnectorView,
} from "../../protocol/generated";
import { Connectors } from "./Connectors";

function field(
  key: string,
  label: string,
  kind: ConnectorField["kind"],
  reusable = false,
): ConnectorField {
  return { key, label, kind, reusable, hint: "" };
}

const forge: ConnectorDescription = {
  name: "forge",
  title: "Forge",
  action: "Connect with Forge",
  description: "Start runs from issues.",
  permission: "Read issues.",
  help: "https://forge.example.test/setup",
  authentication: "installation",
  source: "repository",
  sources: "repositories",
  mode: "links",
  fields: [
    field("FORGE_APP_ID", "App ID", "identifier", true),
    field("FORGE_PRIVATE_KEY", "Private key", "private_key", true),
    field("FORGE_SIGNING_KEY", "Webhook secret", "secret", true),
    field("FORGE_INSTALLATION_ID", "Installation ID", "identifier"),
  ],
  endpoints: [{ label: "App webhook", path: "/forge/webhook" }],
};

const chat: ConnectorDescription = {
  name: "chat",
  title: "Chat",
  action: "Add to Chat",
  description: "Start runs in a channel.",
  permission: "Read channels.",
  help: "https://chat.example.test/setup",
  authentication: "authorization_code",
  consent: {
    url: "https://login.example.test/consent",
    scope: "read",
    client_field: "CHAT_CLIENT_ID",
  },
  source: "channel",
  sources: "channels",
  mode: "groups",
  fields: [
    field("CHAT_CLIENT_ID", "Client ID", "identifier", true),
    field("CHAT_CLIENT_SECRET", "Client secret", "secret", true),
    field("CHAT_SIGNING_KEY", "Signing secret", "secret", true),
  ],
  endpoints: [
    { label: "/yunta command", path: "/chat/commands" },
    { label: "Event subscriptions", path: "/chat/events" },
    { label: "Interactions", path: "/chat/interactions" },
  ],
};

const tracker: ConnectorDescription = {
  name: "tracker",
  title: "Tracker",
  action: "Authorize site",
  description: "Start runs from tickets.",
  permission: "Read tickets.",
  help: "https://tracker.example.test/setup",
  authentication: "service_account",
  source: "project",
  sources: "projects",
  mode: "links",
  fields: [
    field("TRACKER_URL", "Tracker site", "url"),
    field("TRACKER_CLOUD_ID", "Cloud ID", "identifier"),
    field("TRACKER_CLIENT_ID", "Client ID", "identifier"),
    field("TRACKER_CLIENT_SECRET", "Client secret", "secret"),
    field("TRACKER_SIGNING_KEY", "Webhook secret", "secret"),
  ],
  endpoints: [{ label: "Issue and comment webhook", path: "/tracker/webhook" }],
};

const west = { workspace: "west", project: "api" };
const east = { workspace: "east", project: "api" };
const ui = { workspace: "west", project: "ui" };
const repos: ConnectorSource[] = [
  { id: "a", title: "team/core", facts: {} },
  { id: "b", title: "team/site", facts: {} },
  { id: "c", title: "team/app", facts: {} },
];
const permissions = {
  edit_routes: false,
  manage: false,
  rotate: false,
  approve: false,
  delegate: false,
};

function connection(
  routes: Record<string, ConnectorScope> = {},
  overrides: Partial<ConnectorSettings> = {},
): ConnectorSettings {
  return {
    id: "yc-main",
    revision: 8,
    listeners: [],
    state: Object.keys(routes).length ? "running" : "paused",
    account: "Acme",
    policy: { routes, sources: repos },
    authentication: "installation",
    authorized_at_ms: 1700000000000,
    expires_at_ms: 1700003600000,
    permissions: { ...permissions, edit_routes: true, manage: true, rotate: true },
    ...overrides,
  };
}

function program(
  description: ConnectorDescription,
  ...connections: ConnectorSettings[]
): ConnectorView {
  return {
    description,
    state: "installed",
    revision: 23,
    connections,
    allowed: true,
    can_remove: !connections.length,
  };
}

function fixture(...items: ConnectorView[]): ConnectorListResult {
  return {
    can_manage: true,
    can_install: true,
    store: "Keychain",
    allows_all: true,
    requires_approval: false,
    organizations: [],
    consent_redirect: "https://yunta.example.test/connectors/callback",
    remote: true,
    supported: true,
    catalog: {
      targets: [west, east, ui],
      teams: [
        { id: "engineering", name: "Engineering", targets: [west, east] },
        { id: "design", name: "Design", targets: [west, ui] },
      ],
    },
    items,
  };
}

function page(host: ConnectorListResult) {
  const rpc = vi
    .spyOn(yuntaClient, "call")
    .mockRejectedValue(new Error("Unexpected call"))
    .mockResolvedValueOnce(host);
  const dirty = vi.fn();
  const accounts = vi.fn();
  const view = render(<Connectors onDirtyChange={dirty} onAccounts={accounts} />);
  const calls = (method: string) =>
    rpc.mock.calls.filter(([name]) => method === name).map(([, params]) => params);
  const saved = (host: ConnectorListResult) =>
    rpc.mockResolvedValueOnce({ ok: true }).mockResolvedValueOnce(host);
  return { rpc, dirty, accounts, calls, saved, unmount: view.unmount, rerender: view.rerender };
}

const button = (name: string) => screen.getByRole<HTMLButtonElement>("button", { name });
const click = (name: string) => fireEvent.click(button(name));
const open = async (name: string) => fireEvent.click(await screen.findByRole("button", { name }));
const change = (name: string, value: string) =>
  fireEvent.change(screen.getByLabelText(name), { target: { value } });
const toggle = (name: string) => fireEvent.click(screen.getByRole("checkbox", { name }));
const projects = (...items: ConnectorTarget[]): ConnectorScope => ({ kind: "projects", items });

function forgeFields() {
  change("App ID", "123");
  change("Webhook secret", "sample-signing");
  change("Installation ID", "456");
  const key = new File(["sample-key\n"], "example.pem", { type: "application/x-pem-file" });
  fireEvent.change(screen.getByLabelText("Private key"), { target: { files: [key] } });
}

function submitForge() {
  // jsdom still reports a synthetic file as missing during native form validation.
  const form = button("Connect with Forge").form;
  if (!form) throw new Error("Missing Forge form");
  fireEvent.submit(form);
}

function chatFields() {
  change("Client ID", "client-id");
  change("Client secret", "sample-client");
  change("Signing secret", "sample-signing");
}

function confirmAction(name: string) {
  const action = within(screen.getByRole("dialog")).getByRole<HTMLButtonElement>("button", {
    name,
  });
  expect(action.disabled).toBe(true);
  act(() => {
    vi.advanceTimersByTime(CONFIRM_ARM_DELAY_MS);
  });
  expect(action.disabled).toBe(false);
  fireEvent.click(action);
  vi.useRealTimers();
}

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("Connector programs", () => {
  it("identifies a catalog publisher and shows its PNG before installation and credential entry", async () => {
    const icon =
      "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    const beacon = {
      ...program({
        ...tracker,
        name: "beacon",
        title: "Beacon",
        icon_png: icon,
        fields: [field("BEACON_CLIENT_SECRET", "Beacon secret", "secret")],
      }),
      publisher: "Example Labs",
    };
    const { calls, saved } = page(
      fixture(program(forge), program(chat), program(tracker), { ...beacon, state: "available" }),
    );
    const description = "Published by Example Labs";
    const install = await screen.findByRole("button", { name: "Install Beacon", description });
    expect(screen.getByAltText<HTMLImageElement>("").src).toBe(`data:image/png;base64,${icon}`);
    saved(fixture(beacon));
    fireEvent.click(install);
    const secret = await screen.findByLabelText<HTMLInputElement>("Beacon secret");
    expect(calls("connector.install")).toEqual([{ name: "beacon", revision: 23 }]);
    expect(screen.getByRole("heading", { name: "Beacon", description })).toBeTruthy();
    expect(screen.getByAltText<HTMLImageElement>("").src).toBe(`data:image/png;base64,${icon}`);
    expect(secret.type).toBe("password");
  });

  it("keeps a missing or broken catalog icon from borrowing a built-in mark", async () => {
    const github = program({ ...forge, name: "github", title: "GitHub" });
    const { rpc } = page(fixture(github));
    expect(await screen.findByAltText("")).toBeTruthy();
    const addon = { ...github, publisher: "Example Labs" };
    rpc.mockResolvedValueOnce(fixture(addon));
    click("Refresh connectors");
    await screen.findByText("Published by Example Labs");
    expect(screen.queryByAltText("")).toBeNull();
    rpc.mockResolvedValueOnce(
      fixture({ ...addon, description: { ...addon.description, icon_png: "broken" } }),
    );
    click("Refresh connectors");
    fireEvent.error(await screen.findByAltText(""));
    expect(screen.queryByAltText("")).toBeNull();
    expect(button("Set up GitHub").disabled).toBe(false);
  });

  it("installs the listed program and authorizes once without assigning any projects", async () => {
    const { rpc, calls, dirty, saved, accounts } = page(
      fixture({ ...program(forge), state: "available" }),
    );
    saved(fixture(program(forge)));
    await open("Install Forge");
    const secret = await screen.findByLabelText<HTMLInputElement>("Webhook secret");
    expect(calls("connector.install")).toEqual([{ name: "forge", revision: 23 }]);
    expect(screen.getByText(/Installed on this/)).toBeTruthy();
    expect(screen.queryByText("Forge installed.")).toBeNull();
    expect(secret.type).toBe("password");
    expect(screen.getByLabelText<HTMLInputElement>("Private key").accept).toContain(".pem");
    expect(screen.getByLabelText<HTMLInputElement>("Private key").required).toBe(true);
    expect(screen.getByLabelText<HTMLInputElement>("App ID").type).toBe("text");
    expect(screen.getByRole<HTMLAnchorElement>("link", { name: "Forge setup guide" }).href).toBe(
      forge.help,
    );
    expect(screen.getByText(/Keychain/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Link repositories" })).toBeNull();
    forgeFields();
    expect(dirty).toHaveBeenLastCalledWith(true);
    rpc
      .mockResolvedValueOnce({ kind: "connected", connection: "yc-main" })
      .mockResolvedValueOnce(fixture(program(forge, connection())));
    submitForge();
    expect(secret.value).toBe("");
    await screen.findByText("0 of 3 repositories linked");
    expect(document.activeElement?.textContent).toContain("Acme");
    expect(calls("connector.authorize")).toEqual([
      {
        name: "forge",
        revision: 23,
        credentials: {
          FORGE_APP_ID: "123",
          FORGE_PRIVATE_KEY: "sample-key\n",
          FORGE_SIGNING_KEY: "sample-signing",
          FORGE_INSTALLATION_ID: "456",
        },
      },
    ]);
    expect(dirty).toHaveBeenLastCalledWith(false);
    expect(screen.queryByLabelText("Webhook secret")).toBeNull();
    expect(calls("connector.configure")).toEqual([]);
    expect(screen.getByRole("heading", { name: "team/core" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Link team/core" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Save changes" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Uninstall Forge" })).toBeNull();
    click("Linked accounts");
    expect(accounts).toHaveBeenCalledOnce();
  });

  it("retries only the list if a write succeeds and the subsequent reload fails", async () => {
    const { rpc, calls } = page(fixture({ ...program(forge), state: "available" }));
    rpc
      .mockResolvedValueOnce({ ok: true })
      .mockRejectedValueOnce(new Error("The host is offline."));
    await open("Install Forge");
    expect((await screen.findByRole("alert")).textContent).toContain("offline");
    expect(screen.getByText("Forge installed.")).toBeTruthy();
    rpc.mockResolvedValueOnce(fixture(program(forge)));
    click("Retry");
    await screen.findByRole("button", { name: "Connect with Forge" });
    expect(calls("connector.install")).toHaveLength(1);
    expect(calls("connector.list")).toHaveLength(3);
  });

  it("updates and confirms removal at the independent program revision", async () => {
    const { saved, calls } = page(fixture({ ...program(forge), state: "needs_update" }));
    await open("Review Forge");
    expect(screen.queryByLabelText("App ID")).toBeNull();
    saved(fixture({ ...program(forge), revision: 24 }));
    click("Update Forge");
    await screen.findByRole("button", { name: "Connect with Forge" });
    expect(calls("connector.install")).toEqual([{ name: "forge", revision: 23 }]);
    vi.useFakeTimers();
    click("Uninstall Forge");
    expect(screen.getByRole("dialog").textContent).toContain("everyone on this server");
    expect(calls("connector.remove")).toHaveLength(0);
    saved(fixture({ ...program(forge), state: "available" }));
    confirmAction("Uninstall Forge");
    await screen.findByRole("button", { name: "Install Forge" });
    expect(calls("connector.remove")).toEqual([{ name: "forge", revision: 24 }]);
    expect(calls("identity.unlink")).toEqual([]);
  });

  it("keeps unavailable programs separate from those an admin can install", async () => {
    const { calls } = page(
      fixture(
        { ...program(forge), state: "unavailable", can_remove: false },
        { ...program(chat), state: "available" },
      ),
    );
    await open("Review Forge");
    expect(screen.getByText(/can’t read the saved settings/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Uninstall Forge" })).toBeNull();
    click("Connectors");
    expect(button("Install Chat").disabled).toBe(false);
    expect(calls("connector.install")).toEqual([]);
  });

  it("keeps host installation separate from organization administration", async () => {
    const host = fixture(program(forge), { ...program(chat), state: "available" });
    host.can_install = false;
    const { rpc } = page(host);
    await open("Ask admin Chat");
    expect(screen.getByText(/Please install the Chat connector/)).toBeTruthy();
    click("Done");
    click("Set up Forge");
    expect(button("Connect with Forge")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Uninstall Forge" })).toBeNull();
    expect(rpc).toHaveBeenCalledOnce();
  });

  it("shows viewers status without account, routes, credentials, or host controls", async () => {
    const host = fixture({
      ...program(forge, connection({ a: projects(west) }, { permissions })),
      state: "running",
    });
    host.can_manage = false;
    host.can_install = false;
    const { rpc } = page(host);
    await open("View Forge");
    expect(screen.getByText("Running")).toBeTruthy();
    expect(document.body.textContent).not.toContain("Acme");
    expect(document.body.textContent).not.toContain("yc-main");
    expect(document.body.textContent).not.toContain("team/core");
    expect(screen.queryByRole("button", { name: "Uninstall Forge" })).toBeNull();
    expect(rpc).toHaveBeenCalledOnce();
  });

  it("sends external and unsupported installations to the operator", async () => {
    const host = fixture(
      { ...program(forge), state: "external" },
      { ...program(chat), state: "available" },
    );
    host.supported = false;
    host.can_manage = false;
    const { rpc } = page(host);
    await open("Manage Forge");
    expect(screen.getByText("yunta bridge forge --help")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Uninstall Forge" })).toBeNull();
    click("Connectors");
    click("Set up Chat");
    expect(screen.getByText("yunta bridge install chat")).toBeTruthy();
    expect(screen.getByRole<HTMLAnchorElement>("link", { name: "Chat setup guide" }).href).toBe(
      chat.help,
    );
    expect(rpc).toHaveBeenCalledOnce();
  });
});

describe("Connection links", () => {
  it("shows missing destinations and refreshes only the selected account's sources", async () => {
    const host = fixture(program(forge, connection()));
    host.catalog = { targets: [], teams: [] };
    const { rpc, saved, calls } = page(host);
    await open("Configure Forge");
    expect(screen.getByText("Connected")).toBeTruthy();
    expect(screen.queryByText("Paused")).toBeNull();
    expect(screen.getByText(/Add a project in Yunta/)).toBeTruthy();
    expect(screen.getByRole("heading", { name: "team/site" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Link team/site" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Link repositories" })).toBeNull();
    rpc.mockResolvedValueOnce(fixture(program(forge, connection())));
    click("Reload");
    await screen.findByText("0 of 3 repositories linked");
    saved(fixture(program(forge, connection({}, { policy: { routes: {}, sources: [] } }))));
    click("Refresh repositories");
    await screen.findByText(/No repositories found/);
    expect(screen.queryByRole("button", { name: "Link repositories" })).toBeNull();
    saved(fixture(program(forge, connection())));
    click("Refresh repositories");
    await screen.findByRole("heading", { name: "team/core" });
    expect(calls("connector.control")).toEqual([
      { connection: "yc-main", revision: 8, action: "refresh" },
      { connection: "yc-main", revision: 8, action: "refresh" },
    ]);
    expect(calls("connector.authorize")).toEqual([]);
  });

  it("lists authorized repositories before linking and finds results beyond the first page", async () => {
    const sources = Array.from({ length: 170 }, (_, index) => ({
      id: `source-${index}`,
      title: `company/payments-${index}`,
      facts: {},
    }));
    const { calls } = page(
      fixture(program(forge, connection({}, { policy: { sources, routes: {} } }))),
    );
    await open("Configure Forge");
    expect(screen.getByRole("heading", { name: "company/payments-0" })).toBeTruthy();
    expect(screen.queryByRole("heading", { name: "company/payments-169" })).toBeNull();
    change("Search repositories", "  PAYMENTS-169  ");
    expect(screen.getByRole("heading", { name: "company/payments-169" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: /Link company/ })).toBeNull();
    expect(screen.queryByRole("button", { name: "By project" })).toBeNull();
    expect(calls("connector.configure")).toEqual([]);
    expect(calls("connector.set_project_sources")).toEqual([]);
  });

  it("keeps unavailable projects and sources visible until the editor removes them", async () => {
    const old = { workspace: "archived", project: "api" };
    const { saved, calls } = page(
      fixture(
        program(
          forge,
          connection({
            a: projects(old, east),
            b: projects(old, west),
            removed: projects(ui),
          }),
        ),
      ),
    );
    await open("Configure Forge");
    expect(screen.getByText(/destinations are unavailable/)).toBeTruthy();
    expect(screen.getByText(/can’t access every linked repository/)).toBeTruthy();
    expect(screen.getAllByText(/archived \/ api/)).toHaveLength(2);
    click("Remove unavailable links");
    expect(calls("connector.configure")).toHaveLength(0);
    expect(screen.queryByRole("alert")).toBeNull();
    const routes = { a: projects(east), b: projects(west) };
    saved(fixture(program(forge, connection(routes))));
    click("Save changes");
    await screen.findByText("Links saved.");
    expect(calls("connector.configure")).toEqual([{ connection: "yc-main", revision: 8, routes }]);
  });

  it("limits an organization’s channels and previews to its own projects", async () => {
    const host = fixture(
      program(chat, connection({ a: { kind: "all" } }, { authentication: "authorization_code" })),
    );
    host.organizations = [{ id: "west", name: "West team" }];
    const restricted = {
      ...host,
      organization: "west",
      store: "Vault",
      allows_all: false,
      requires_approval: true,
      catalog: { targets: [west], teams: [] },
    };
    const { rpc, calls, saved } = page(host);
    await screen.findByLabelText("Organization");
    rpc.mockResolvedValueOnce(restricted);
    change("Organization", "west");
    await open("Configure Chat");
    expect(screen.getByText(/destinations are unavailable/)).toBeTruthy();
    click("Edit team/core");
    expect(
      screen.getByRole<HTMLOptionElement>("option", { name: "All projects (1)" }).disabled,
    ).toBe(true);
    change("Available projects", "projects");
    expect(screen.queryByRole("checkbox", { name: "east / api" })).toBeNull();
    toggle("west / api");
    click("Apply");
    expect(screen.getByText(/approver must review link changes/)).toBeTruthy();
    rpc.mockResolvedValueOnce({ targets: [west] });
    click("Preview team/core");
    await screen.findByRole("checkbox", { name: "west / api" });
    click("Close");
    expect(calls("connector.preview")).toEqual([{ organization: "west", scope: projects(west) }]);
    const pending = connection(
      { a: projects(west) },
      { state: "awaiting_approval", requested_by: "alice" },
    );
    saved({ ...restricted, items: [program(chat, pending)] });
    click("Save changes");
    await screen.findByText("Awaiting approval");
    expect(screen.getByText("Requested by alice.")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Approve" })).toBeNull();
    expect(calls("connector.list")).toEqual([
      {},
      { organization: "west" },
      { organization: "west" },
    ]);
    click("Connectors");
    rpc.mockResolvedValueOnce(host);
    change("Organization", "");
    await screen.findByRole("button", { name: "Configure Chat" });
    expect(calls("connector.list").at(-1)).toEqual({});
  });

  it("previews linked destinations without editing them from the account", async () => {
    const { rpc, calls } = page(
      fixture(program(forge, connection({ a: projects(east), b: projects(west) }))),
    );
    await open("Configure Forge");
    expect(screen.queryByRole("button", { name: /Edit links/ })).toBeNull();
    expect(screen.queryByRole("button", { name: "Link repositories" })).toBeNull();
    rpc.mockResolvedValueOnce({ targets: [east] });
    click("Preview team/core");
    await screen.findByRole("checkbox", { name: "east / api" });
    expect(screen.queryByRole("checkbox", { name: "west / api" })).toBeNull();
    toggle("east / api");
    click("Review");
    expect(screen.getByText(/Preview only/)).toBeTruthy();
    click("Done");
    expect(calls("connector.preview")).toEqual([{ scope: projects(east) }]);
    expect(calls("connector.configure")).toEqual([]);
    expect(calls("connector.set_project_sources")).toEqual([]);
  });

  it("counts overlapping teams once and finds a workspace project among 120 choices", async () => {
    const channels = connection({ a: { kind: "all" } }, { authentication: "authorization_code" });
    channels.policy.sources = repos.map(({ id }) => ({ id, title: `#${id}`, facts: {} }));
    const host = fixture(program(chat, channels));
    const more = Array.from({ length: 117 }, (_, i) => ({
      workspace: "east",
      project: `project-${i + 4}`,
    }));
    host.catalog.targets.push(...more);
    const { rpc, calls } = page(host);
    await open("Configure Chat");
    click("Edit #a");
    change("Available projects", "teams");
    toggle("Engineering");
    toggle("Design");
    expect(screen.getByText("3 projects")).toBeTruthy();
    click("Apply");
    click("Add channel");
    click("#b");
    change("Available projects", "projects");
    const search = screen.getByRole("searchbox");
    fireEvent.change(search, { target: { value: "project-120" } });
    fireEvent.keyDown(search, { key: "ArrowDown" });
    expect(document.activeElement).toBe(
      screen.getByRole("checkbox", { name: "east / project-120" }),
    );
    toggle("east / project-120");
    change("Search projects or teams", "Design");
    toggle("west / api");
    click("Show selected (2)");
    expect(screen.getAllByRole("checkbox")).toHaveLength(2);
    click("Add channel");
    click("Add channel");
    click("#c");
    change("Available projects", "all");
    click("Add channel");
    rpc.mockResolvedValueOnce({ ok: true }).mockResolvedValueOnce(host);
    click("Save changes");
    await screen.findByText("Links saved.");
    expect(calls("connector.configure")).toEqual([
      {
        connection: "yc-main",
        revision: 8,
        routes: {
          a: { kind: "teams", items: ["engineering", "design"] },
          b: projects(west, { workspace: "east", project: "project-120" }),
          c: { kind: "all" },
        },
      },
    ]);
  });
});

describe("Connection preferences", () => {
  const configurable: ConnectorDescription = {
    ...forge,
    options: [
      {
        key: "drafts",
        label: "Include drafts",
        hint: "Receive requests from draft issues.",
        control: { kind: "toggle", default: false },
      },
      {
        key: "updates",
        label: "Post updates",
        hint: "Choose when to comment on an issue.",
        control: {
          kind: "select",
          default: "always",
          choices: [
            { value: "always", label: "After every run" },
            { value: "failure", label: "Only on failure" },
          ],
        },
      },
    ],
  };
  const options = { drafts: true, updates: "failure" };

  it("lets a manager save the full set of preferences without links or route access", async () => {
    const account = connection({}, { options, permissions: { ...permissions, manage: true } });
    const host = { ...fixture(program(configurable, account)), can_manage: false };
    const { calls, dirty, saved } = page(host);
    await open("Configure Forge");
    expect(screen.queryByRole("button", { name: "Link repositories" })).toBeNull();
    const drafts = screen.getByRole<HTMLInputElement>("checkbox", {
      name: "Include drafts",
      description: "Receive requests from draft issues.",
    });
    const updates = screen.getByRole<HTMLSelectElement>("combobox", {
      name: "Post updates",
      description: "Choose when to comment on an issue.",
    });
    expect(drafts.checked).toBe(true);
    expect(updates.selectedOptions[0]?.textContent).toBe("Only on failure");
    toggle("Include drafts");
    expect(dirty).toHaveBeenLastCalledWith(true);
    expect(button("Suspend").disabled).toBe(true);
    click("Reload");
    click("Cancel");
    expect(drafts.checked).toBe(false);
    toggle("Include drafts");
    expect(dirty).toHaveBeenLastCalledWith(false);
    expect(screen.queryByRole("button", { name: "Save changes" })).toBeNull();
    change("Post updates", "always");
    const next = { drafts: true, updates: "always" };
    saved({ ...host, items: [program(configurable, { ...account, revision: 9, options: next })] });
    click("Save changes");
    await screen.findByText("Settings saved.");
    expect(calls("connector.configure")).toStrictEqual([
      { connection: "yc-main", revision: 8, options: next },
    ]);
    expect(dirty).toHaveBeenLastCalledWith(false);
  });

  it("saves preferences without submitting project links and keeps them out of credential entry", async () => {
    const account = connection({ a: projects(west) }, { options });
    const { calls, saved } = page(fixture(program(configurable, account)));
    await open("Configure Forge");
    click("Change credentials");
    expect(screen.queryByLabelText("Include drafts")).toBeNull();
    expect(screen.queryByLabelText("Post updates")).toBeNull();
    click("Cancel");
    toggle("Include drafts");
    expect(screen.queryByRole("button", { name: "Link team/site" })).toBeNull();
    const routes = { a: projects(west) };
    const next = { drafts: false, updates: "failure" };
    saved(fixture(program(configurable, connection(routes, { revision: 9, options: next }))));
    click("Save changes");
    await screen.findByText("Settings saved.");
    expect(calls("connector.configure")).toStrictEqual([
      { connection: "yc-main", revision: 8, options: next },
    ]);
  });

  it("shows the catalog to a route editor while preferences stay read-only", async () => {
    const account = connection({}, { options, permissions: { ...permissions, edit_routes: true } });
    const { calls } = page(fixture(program(configurable, account)));
    await open("Configure Forge");
    expect(screen.getByLabelText("Include drafts").matches(":disabled")).toBe(true);
    expect(screen.getByLabelText("Post updates").matches(":disabled")).toBe(true);
    expect(screen.getByText("team/core")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Link team/core" })).toBeNull();
    expect(calls("connector.configure")).toHaveLength(0);
  });

  it("shows an approver the saved values even when there are no links", async () => {
    const pending = connection(
      {},
      {
        options,
        state: "awaiting_approval",
        permissions: { ...permissions, approve: true },
      },
    );
    page({ ...fixture(program(configurable, pending)), can_manage: false });
    await open("Configure Forge");
    const drafts = screen.getByLabelText<HTMLInputElement>("Include drafts");
    const updates = screen.getByLabelText<HTMLSelectElement>("Post updates");
    expect(drafts.checked).toBe(true);
    expect(updates.value).toBe("failure");
    expect(drafts.matches(":disabled")).toBe(true);
    expect(updates.matches(":disabled")).toBe(true);
    expect(screen.queryByRole("button", { name: "Save changes" })).toBeNull();
    expect(button("Approve").disabled).toBe(false);
  });

  it("submits only preferences for approval when an unchanged link is unavailable", async () => {
    const account = connection({ removed: projects(west) }, { options });
    const host = { ...fixture(program(configurable, account)), requires_approval: true };
    const { calls, saved } = page(host);
    await open("Configure Forge");
    expect(screen.getByText(/can’t access every linked repository/)).toBeTruthy();
    toggle("Include drafts");
    expect(screen.getByText(/approver must review these changes/)).toBeTruthy();
    const next = { drafts: false, updates: "failure" };
    const pending = {
      ...account,
      options: next,
      revision: 9,
      state: "awaiting_approval",
    } satisfies ConnectorSettings;
    saved({ ...host, items: [program(configurable, pending)] });
    click("Save changes");
    await screen.findByText("Awaiting approval");
    expect(screen.queryByText("Settings saved.")).toBeNull();
    expect(calls("connector.configure")).toStrictEqual([
      { connection: "yc-main", revision: 8, options: next },
    ]);
  });
});

describe("Account authorization", () => {
  it("offers eligible registrations and focuses the new installation after a reordered reload", async () => {
    const first = connection({ a: projects(west) });
    const revoked = connection(
      {},
      { id: "revoking", account: "Closing account", state: "revoking" },
    );
    const editor = connection(
      {},
      {
        id: "editor",
        account: "Other account",
        permissions: { ...permissions, edit_routes: true },
      },
    );
    const host = {
      ...fixture(program(forge, first, revoked, editor)),
      organization: "acme",
      can_install: false,
      organizations: [{ id: "acme", name: "Acme organization" }],
    };
    const { rpc, calls } = page(host);
    await open("Configure Forge");
    click("Connect another");
    const registration = screen.getByLabelText<HTMLSelectElement>("App registration");
    expect(Array.from(registration.options, (option) => option.value)).toEqual(["yc-main", ""]);
    expect(screen.queryByLabelText("Private key")).toBeNull();
    change("App registration", "");
    change("Webhook secret", "temporary");
    change("App registration", "yc-main");
    expect(screen.queryByLabelText("Webhook secret")).toBeNull();
    change("Installation ID", "999");
    const added = connection(
      {},
      {
        id: "yc-new",
        account: "New store",
        revision: 19,
        policy: { sources: [{ id: "a", title: "store/shop", facts: {} }], routes: {} },
      },
    );
    rpc
      .mockResolvedValueOnce({ kind: "connected", connection: "yc-new" })
      .mockResolvedValueOnce({ ...host, items: [program(forge, first, added)] });
    click("Connect with Forge");
    await screen.findByRole("heading", { name: "New store" });
    expect(screen.getByLabelText<HTMLSelectElement>("Connection").value).toBe("yc-new");
    expect(screen.getByText("store/shop")).toBeTruthy();
    expect(screen.queryByText("team/core")).toBeNull();
    expect(calls("connector.authorize")).toEqual([
      {
        name: "forge",
        revision: 23,
        organization: "acme",
        registration: "yc-main",
        credentials: { FORGE_INSTALLATION_ID: "999" },
      },
    ]);
    expect(calls("connector.list")).toEqual([{}, { organization: "acme" }]);
    rpc.mockResolvedValueOnce({ ...host, items: [program(forge, first)] });
    click("Reload");
    expect((await screen.findByRole("alert")).textContent).toContain("no longer available");
    expect(screen.queryByRole("button", { name: "Link repositories" })).toBeNull();
    change("Connection", "yc-main");
    expect(screen.getByText("team/core")).toBeTruthy();
  });

  it("rotates one credential at the connection revision without reading it back or changing links", async () => {
    const account = connection(
      { a: projects(west) },
      { state: "reconnect", permissions: { ...permissions, rotate: true } },
    );
    const host = { ...fixture(program(forge, account)), can_manage: false, can_install: false };
    const { rpc, calls } = page(host);
    await open("Configure Forge");
    expect(screen.getByText("Reconnect required")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Connect another" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Refresh repositories" })).toBeNull();
    click("Change credentials");
    expect(screen.getByLabelText<HTMLInputElement>("Webhook secret").value).toBe("");
    change("Webhook secret", "new-signature");
    rpc
      .mockResolvedValueOnce({ kind: "connected", connection: "yc-main" })
      .mockResolvedValueOnce(host);
    click("Connect with Forge");
    await screen.findByText("Credentials replaced.");
    expect(screen.getByText("team/core")).toBeTruthy();
    expect(calls("connector.authorize")).toEqual([
      {
        name: "forge",
        connection: "yc-main",
        revision: 8,
        credentials: { FORGE_SIGNING_KEY: "new-signature" },
      },
    ]);
    expect(calls("connector.configure")).toEqual([]);
  });

  it("keeps a credential draft until the operator confirms discarding it", async () => {
    const { rpc, dirty } = page(fixture(program(forge, connection())));
    await open("Configure Forge");
    click("Change credentials");
    change("Webhook secret", "private-input");
    click("Connectors");
    expect(screen.getByRole("dialog", { name: "Discard unsaved changes?" })).toBeTruthy();
    click("Cancel");
    expect(screen.getByLabelText<HTMLInputElement>("Webhook secret").value).toBe("private-input");
    vi.useFakeTimers();
    click("Connectors");
    confirmAction("Discard changes");
    expect(button("Configure Forge")).toBe(document.activeElement);
    expect(dirty).toHaveBeenLastCalledWith(false);
    click("Configure Forge");
    click("Change credentials");
    expect(screen.getByLabelText<HTMLInputElement>("Webhook secret").value).toBe("");
    expect(rpc).toHaveBeenCalledOnce();
  });

  it("clears submitted inputs and keeps rejected credential data out of diagnostics", async () => {
    const host = fixture(program(forge));
    const { rpc, calls, dirty } = page(host);
    await open("Set up Forge");
    forgeFields();
    rpc.mockRejectedValueOnce(
      new YuntaRpcError({
        code: "conflict",
        rule: "connector_revision",
        problem: "Another user saved sample-signing.",
        fix: "Use sample-key.",
        fault_id: "sample-signing",
        data: { token: "sample-key" },
      }),
    );
    submitForge();
    expect((await screen.findByRole("alert")).textContent).toContain("state changed");
    expect(button("Connect with Forge").matches(":disabled")).toBe(true);
    expect(screen.getByLabelText<HTMLInputElement>("Webhook secret").value).toBe("");
    expect(screen.getByLabelText<HTMLInputElement>("App ID").value).toBe("");
    click("Technical details");
    expect(document.body.textContent).not.toMatch(/sample-signing|sample-key/);
    expect(dirty).toHaveBeenLastCalledWith(false);
    rpc.mockResolvedValueOnce(host);
    click("Reload settings");
    await screen.findByLabelText("App ID");
    expect(calls("connector.authorize")).toHaveLength(1);
  });

  it("aborts an outstanding sign-in on unmount and keeps rerenders harmless", async () => {
    const { rpc, calls, unmount, rerender, accounts, dirty } = page({
      ...fixture(program(chat)),
      remote: false,
    });
    await screen.findByText(/while it’s awake/);
    click("Set up Chat");
    chatFields();
    rpc.mockImplementationOnce(() => new Promise(() => {}));
    await act(async () => click("Add to Chat"));
    expect(button("Connectors").disabled).toBe(true);
    expect(dirty).toHaveBeenLastCalledWith(true);
    const signal = rpc.mock.calls.at(-1)?.[2]?.signal;
    rerender(<Connectors onDirtyChange={(value) => dirty(value)} onAccounts={accounts} />);
    expect(signal?.aborted).toBe(false);
    unmount();
    expect(signal?.aborted).toBe(true);
    expect(dirty).toHaveBeenLastCalledWith(false);
    expect(calls("connector.authorize")).toHaveLength(1);
  });

  it("uses the complete service account setup for every new Tracker site", async () => {
    const site = connection({}, { authentication: "service_account" });
    const { rpc, calls } = page(fixture(program(tracker, site)));
    await open("Configure Tracker");
    click("Connect another");
    expect(screen.queryByLabelText("App registration")).toBeNull();
    expect(screen.getByLabelText<HTMLInputElement>("Tracker site").type).toBe("url");
    change("Tracker site", "https://tracker.example.test");
    change("Cloud ID", "site-id");
    change("Client ID", "client-id");
    change("Client secret", "fixture-secret");
    change("Webhook secret", "sample-signing");
    const added = connection(
      {},
      { id: "second", account: "Second site", authentication: "service_account" },
    );
    rpc
      .mockResolvedValueOnce({ kind: "connected", connection: "second" })
      .mockResolvedValueOnce(fixture(program(tracker, site, added)));
    click("Authorize site");
    await screen.findByRole("heading", { name: "Second site" });
    expect(calls("connector.authorize")).toEqual([
      {
        name: "tracker",
        revision: 23,
        credentials: {
          TRACKER_URL: "https://tracker.example.test",
          TRACKER_CLOUD_ID: "site-id",
          TRACKER_CLIENT_ID: "client-id",
          TRACKER_CLIENT_SECRET: "fixture-secret",
          TRACKER_SIGNING_KEY: "sample-signing",
        },
      },
    ]);
    expect(screen.getByRole("heading", { name: "Tracker projects" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "By Yunta project" })).toBeNull();
  });
});

describe("Chat consent", () => {
  const consent = {
    kind: "consent",
    pending_id: "private-id",
    url: "https://login.example.test/consent?state=public-state",
  };
  const workspace = connection({}, { authentication: "authorization_code" });

  it("copies only the redirect and finishes consent in the original tab", async () => {
    const host = fixture(program(chat));
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    const { rpc, calls, dirty } = page(host);
    await open("Set up Chat");
    click("Copy Chat redirect URL");
    await screen.findByText("Copied", { selector: "button" });
    expect(writeText).toHaveBeenCalledWith(host.consent_redirect);
    chatFields();
    vi.useFakeTimers();
    rpc
      .mockResolvedValueOnce(consent)
      .mockResolvedValueOnce({ kind: "waiting" })
      .mockResolvedValueOnce({ kind: "connected", connection: "yc-main" })
      .mockResolvedValueOnce(fixture(program(chat, workspace)));
    await act(async () => click("Add to Chat"));
    const link = screen.getByRole<HTMLAnchorElement>("link", { name: "Open Chat" });
    expect(link.href).toBe(consent.url);
    expect(link.rel).toBe("noopener noreferrer");
    expect(link.target).toBe("_blank");
    expect(document.activeElement).toBe(link);
    expect(document.body.innerHTML).not.toMatch(/sample-client|sample-signing|private-id/);
    expect(screen.queryByLabelText("Client secret")).toBeNull();
    expect(calls("connector.authorize")).toEqual([
      {
        name: "chat",
        revision: 23,
        credentials: {
          CHAT_CLIENT_ID: "client-id",
          CHAT_CLIENT_SECRET: "sample-client",
          CHAT_SIGNING_KEY: "sample-signing",
        },
      },
    ]);
    await act(async () => vi.advanceTimersByTimeAsync(2000));
    expect(screen.getByRole("link", { name: "Open Chat" })).toBe(link);
    await act(async () => vi.advanceTimersByTimeAsync(2000));
    expect(button("Add channel")).toBeTruthy();
    expect(calls("connector.complete")).toEqual([
      { pending_id: "private-id", cancel: false },
      { pending_id: "private-id", cancel: false },
    ]);
    expect(dirty).toHaveBeenLastCalledWith(false);
    expect(writeText).toHaveBeenCalledOnce();
    expect(window.localStorage.length).toBe(0);
    expect(window.sessionStorage.length).toBe(0);
  });

  it("uses a saved app with no fields and cancels an outstanding poll without a late sign-in", async () => {
    const { rpc, calls } = page(fixture(program(chat, workspace)));
    await open("Configure Chat");
    click("Connect another");
    expect(screen.queryByLabelText("Client ID")).toBeNull();
    expect(screen.queryByLabelText("Client secret")).toBeNull();
    expect(screen.queryByLabelText("Signing secret")).toBeNull();
    vi.useFakeTimers();
    let finish: () => void;
    const delayed = new Promise<void>((resolve) => {
      finish = resolve;
    });
    rpc
      .mockResolvedValueOnce(consent)
      .mockImplementationOnce(async () => {
        await delayed;
        return { kind: "connected", connection: "too-late" };
      })
      .mockResolvedValueOnce({ kind: "cancelled" });
    await act(async () => click("Add to Chat"));
    expect(calls("connector.authorize")).toEqual([
      { name: "chat", revision: 23, registration: "yc-main", credentials: {} },
    ]);
    await act(async () => vi.advanceTimersByTimeAsync(2000));
    const signal = rpc.mock.calls.at(-1)?.[2]?.signal;
    await act(async () => click("Cancel"));
    expect(signal?.aborted).toBe(true);
    await act(async () => finish());
    await act(async () => vi.advanceTimersByTimeAsync(20000));
    expect(screen.getByText("Chat authorization cancelled.")).toBeTruthy();
    expect(calls("connector.complete")).toEqual([
      { pending_id: "private-id", cancel: false },
      { pending_id: "private-id", cancel: true },
    ]);
    expect(calls("connector.list")).toHaveLength(1);
  });

  it("ends pending consent on unmount and does not send another poll", async () => {
    const { rpc, calls, unmount } = page(fixture(program(chat)));
    await open("Set up Chat");
    chatFields();
    vi.useFakeTimers();
    rpc.mockResolvedValueOnce(consent).mockResolvedValueOnce({ kind: "cancelled" });
    await act(async () => click("Add to Chat"));
    unmount();
    await act(async () => vi.advanceTimersByTimeAsync(10000));
    expect(calls("connector.complete")).toEqual([{ pending_id: "private-id", cancel: true }]);
  });

  it.each([
    { step: "authorize", rule: "connector_vault", remote: false },
    { step: "authorize", rule: "connector_vault_config", remote: true },
    { step: "complete", rule: "connector_vault", remote: true },
    { step: "complete", rule: "connector_vault_config", remote: false },
  ])("shows how to restore access when $step returns $rule", async ({ step, rule, remote }) => {
    const { rpc } = page({ ...fixture(program(chat)), remote });
    await open("Set up Chat");
    chatFields();
    vi.useFakeTimers();
    if (step === "complete") rpc.mockResolvedValueOnce(consent);
    rpc.mockRejectedValueOnce(
      new YuntaRpcError({
        code: "unavailable",
        rule,
        problem: "Cannot save sample-client.",
        fix: "Check sample-signing.",
        fault_id: "private-id",
        retry_after_ms: 56789,
        data: { field: "CHAT_CLIENT_SECRET" },
      }),
    );
    await act(async () => click("Add to Chat"));
    await act(async () => vi.advanceTimersByTimeAsync(2000));
    const alert = screen.getByRole("alert").textContent;
    expect(alert).toContain("credential store");
    expect(alert).toContain(remote ? "Ask your server administrator" : "Unlock");
    click("Technical details");
    expect(document.body.textContent).not.toMatch(
      /sample-client|sample-signing|private-id|CHAT_CLIENT_SECRET|connector_vault|56789/,
    );
  });

  it("stops on a typed completion error without exposing the pending ID", async () => {
    const { rpc, calls } = page(fixture(program(chat)));
    await open("Set up Chat");
    chatFields();
    vi.useFakeTimers();
    rpc.mockResolvedValueOnce(consent).mockRejectedValueOnce(
      new YuntaRpcError({
        code: "refused",
        rule: "connector_authorization",
        problem: "Refused private-id",
        fault_id: "sample-client",
      }),
    );
    await act(async () => click("Add to Chat"));
    await act(async () => vi.advanceTimersByTimeAsync(15000));
    expect(screen.getByRole("alert").textContent).toContain("credentials and permissions");
    click("Technical details");
    expect(document.body.innerHTML).not.toMatch(/private-id|sample-client/);
    expect(calls("connector.complete")).toHaveLength(1);
    expect(screen.getByLabelText<HTMLInputElement>("Client secret").value).toBe("");
  });

  it.each([
    "http://login.example.test/consent?state=public",
    "https://login.example.test.other.test/consent?state=public",
    "https://login.example.test/consent/other?state=public",
    "https://user@login.example.test/consent?state=public",
    "https://login.example.test:9443/consent?state=public",
    "https://login.example.test/consent?state=public#other",
    "https://login.example.test/consent?state=private%2Did",
    "https://login.example.test/consent?state=private-id",
  ])("discards an invalid consent URL before it can become a link (%s)", async (url) => {
    const { rpc, calls } = page(fixture(program(chat)));
    await open("Set up Chat");
    chatFields();
    rpc.mockResolvedValueOnce({ ...consent, url }).mockResolvedValueOnce({ kind: "cancelled" });
    click("Add to Chat");
    await screen.findByRole("alert");
    expect(screen.queryByRole("link", { name: "Open Chat" })).toBeNull();
    expect(calls("connector.complete")).toEqual([{ pending_id: "private-id", cancel: true }]);
  });

  it("explains the missing public address before requesting any Chat credentials", async () => {
    const { rpc } = page({ ...fixture(program(chat)), consent_redirect: null });
    await open("Set up Chat");
    expect(screen.getByText(/configure a public HTTPS URL/)).toBeTruthy();
    expect(screen.queryByLabelText("Client secret")).toBeNull();
    expect(rpc).toHaveBeenCalledOnce();
  });

  it("requires HTTPS even when the returned consent URL matches the catalog", async () => {
    const endpoint = "http://login.example.test/consent";
    const description = {
      ...chat,
      consent: { url: endpoint, scope: "read", client_field: "CHAT_CLIENT_ID" },
    };
    const { rpc, calls } = page(fixture(program(description)));
    await open("Set up Chat");
    chatFields();
    rpc
      .mockResolvedValueOnce({ ...consent, url: `${endpoint}?state=public` })
      .mockResolvedValueOnce({ kind: "cancelled" });
    click("Add to Chat");
    await screen.findByRole("alert");
    expect(screen.queryByRole("link", { name: "Open Chat" })).toBeNull();
    expect(calls("connector.complete")).toEqual([{ pending_id: "private-id", cancel: true }]);
  });
});

describe("Webhooks and recovery", () => {
  const first = {
    source: "a",
    port: 8432,
    running: false,
    received: true,
    callback: "/hooks/forge/app",
  };
  const second = {
    source: "b",
    port: 8433,
    running: true,
    received: false,
    callback: "/hooks/forge/app",
  };

  it("shows one app webhook and distinct listener health for every repository", async () => {
    const settings = connection(
      { a: projects(west), b: projects(east) },
      { state: "stopped", listeners: [first, second] },
    );
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    page(fixture(program(forge, settings)));
    await open("Configure Forge");
    expect(screen.getByText("Webhook pending").parentElement?.textContent).toContain("Running");
    expect(screen.getByText("Webhook verified").parentElement?.textContent).toContain("Stopped");
    expect(screen.getAllByText("App webhook")).toHaveLength(1);
    click("Copy App webhook address");
    await screen.findByText("Copied", { selector: "button" });
    expect(writeText).toHaveBeenCalledWith(
      "https://yunta.example.test/hooks/forge/app/forge/webhook",
    );
    expect(document.body.textContent).not.toContain("127.0.0.1");
  });

  it("copies the separate Chat endpoints and preserves the local Tracker address", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    const { rpc } = page(
      fixture(
        program(
          chat,
          connection(
            { a: projects(west) },
            {
              authentication: "authorization_code",
              listeners: [
                { port: 8432, running: true, received: true, callback: "/hooks/chat/app" },
              ],
            },
          ),
        ),
      ),
    );
    await open("Configure Chat");
    click("Copy /yunta command address");
    click("Copy Event subscriptions address");
    click("Copy Interactions address");
    expect(writeText.mock.calls).toEqual([
      ["https://yunta.example.test/hooks/chat/app/chat/commands"],
      ["https://yunta.example.test/hooks/chat/app/chat/events"],
      ["https://yunta.example.test/hooks/chat/app/chat/interactions"],
    ]);
    click("Connectors");
    rpc.mockResolvedValueOnce({
      ...fixture(
        program(
          tracker,
          connection(
            { a: projects(west) },
            {
              authentication: "service_account",
              listeners: [{ port: 8433, running: true, received: true }],
            },
          ),
        ),
      ),
      remote: false,
    });
    click("Refresh connectors");
    await open("Configure Tracker");
    click("Copy Issue and comment webhook address");
    await screen.findByText("Copied", { selector: "button" });
    expect(writeText).toHaveBeenLastCalledWith("http://127.0.0.1:8433/tracker/webhook");
  });

  it("keeps webhook refresh scoped and protects drafts across a conflicting update", async () => {
    const settings = connection({ b: projects(west) }, { listeners: [second] });
    const host = {
      ...fixture(program({ ...forge, mode: "groups" }, settings)),
      organization: "west",
    };
    const { rpc, calls, dirty } = page(host);
    await screen.findByRole("button", { name: "Configure Forge" });
    vi.useFakeTimers();
    click("Configure Forge");
    click("Edit team/site");
    toggle("west / ui");
    click("Apply");
    const verified = { ...settings, listeners: [{ ...second, received: true }] };
    rpc.mockResolvedValueOnce({
      ...host,
      items: [program({ ...forge, mode: "groups" }, { ...verified, revision: 9 })],
    });
    await act(async () => window.dispatchEvent(new Event("focus")));
    expect(screen.queryByText("Webhook verified")).toBeNull();
    rpc.mockResolvedValueOnce({
      ...host,
      items: [program({ ...forge, mode: "groups" }, verified)],
    });
    await act(async () => vi.advanceTimersByTimeAsync(5000));
    expect(screen.getByText("Webhook verified")).toBeTruthy();
    expect(screen.getByText("Selected projects · 2 projects")).toBeTruthy();
    expect(dirty).toHaveBeenLastCalledWith(true);
    await act(async () => vi.advanceTimersByTimeAsync(60000));
    expect(calls("connector.list")).toEqual([
      {},
      { organization: "west" },
      { organization: "west" },
    ]);
  });

  it("blocks sign-in for an unavailable store, a locked program or a restricted provider", async () => {
    const { rpc } = page({ ...fixture(program(forge)), store: "Unavailable" });
    await open("Set up Forge");
    expect(screen.getByRole("alert").textContent).toContain("credential store is unavailable");
    expect(screen.queryByLabelText("Webhook secret")).toBeNull();
    rpc.mockResolvedValueOnce(fixture({ ...program(forge), state: "locked", can_remove: false }));
    click("Reload");
    expect((await screen.findByRole("alert")).textContent).toContain("unlock the credential store");
    expect(screen.queryByLabelText("Webhook secret")).toBeNull();
    rpc.mockResolvedValueOnce(fixture({ ...program(forge), allowed: false }));
    click("Reload");
    await screen.findByText(/policy restricts this connector/);
    expect(screen.queryByLabelText("Webhook secret")).toBeNull();
    expect(button("Uninstall Forge")).toBeTruthy();
  });
});

describe("Connection permissions", () => {
  const access = {
    editors: ["alice"],
    managers: ["group:ops"],
    rotators: ["team:checkout"],
    approvers: ["lee"],
  };

  it("saves the difference between selected users, nobody, and ordinary linked access", async () => {
    const settings = connection({}, { permissions: { ...permissions, delegate: true }, access });
    const { saved, calls, dirty } = page(fixture(program(forge, settings)));
    await open("Configure Forge");
    expect(screen.queryByLabelText("Edit links")).toBeNull();
    expect(screen.queryByRole("button", { name: "Suspend" })).toBeNull();
    click("Connection access");
    expect(screen.getByLabelText<HTMLSelectElement>("Who can start runs").value).toBe("any");
    expect(screen.getByLabelText<HTMLTextAreaElement>("Manage this connection").value).toBe(
      "group:ops",
    );
    change("Who can start runs", "selected");
    expect(button("Save access").disabled).toBe(true);
    change("Allowed people, groups and teams", "alice, group:ops\nteam:checkout, alice");
    change("Edit links", "alice, bob");
    expect(dirty).toHaveBeenLastCalledWith(true);
    const limited = {
      ...access,
      editors: ["alice", "bob"],
      users: ["alice", "group:ops", "team:checkout"],
    };
    saved(fixture(program(forge, { ...settings, revision: 9, access: limited })));
    click("Save access");
    await screen.findByText("Connection access saved.");
    click("Connection access");
    change("Who can start runs", "none");
    expect(screen.getByText(/blocks all requests/)).toBeTruthy();
    saved(
      fixture(program(forge, { ...settings, revision: 10, access: { ...limited, users: [] } })),
    );
    click("Save access");
    await screen.findByRole("button", { name: "Connection access" });
    click("Connection access");
    expect(screen.getByLabelText<HTMLSelectElement>("Who can start runs").value).toBe("none");
    change("Who can start runs", "any");
    saved(fixture(program(forge, settings)));
    click("Save access");
    await screen.findByRole("button", { name: "Connection access" });
    expect(dirty).toHaveBeenLastCalledWith(false);
    expect(calls("connector.access")).toEqual([
      { connection: "yc-main", revision: 8, access: limited },
      { connection: "yc-main", revision: 9, access: { ...limited, users: [] } },
      { connection: "yc-main", revision: 10, access: { ...access, editors: ["alice", "bob"] } },
    ]);
    expect(calls("connector.configure")).toEqual([]);
  });

  it.each(["Approve", "Reject"])(
    "lets an approver %s a pending account without granting edit rights",
    async (decision) => {
      const settings = connection(
        { a: projects(west) },
        {
          state: "awaiting_approval",
          requested_by: "sam",
          permissions: { ...permissions, approve: true },
          access,
          proposed_access: {
            users: [],
            editors: ["alice", "bob"],
            managers: [],
            rotators: ["group:ops"],
            approvers: ["pat"],
          },
        },
      );
      const host = {
        ...fixture(program(forge, settings)),
        can_manage: false,
        can_install: false,
        organization: "west",
        organizations: [{ id: "west", name: "West team" }],
      };
      const { saved, calls } = page(host);
      await open("Configure Forge");
      expect(screen.getByText("Requested by sam.")).toBeTruthy();
      expect(screen.getByText("team/core")).toBeTruthy();
      const table = within(screen.getByRole("table", { name: "Access changes" }));
      expect(table.getAllByRole("columnheader").map((header) => header.textContent)).toEqual([
        "Permission",
        "Current",
        "Proposed",
      ]);
      for (const [label, before, after] of [
        ["Who can start runs", "Any linked person with project access", "Nobody"],
        ["Edit links", "alice", "alice, bob"],
        ["Manage this connection", "group:ops", "No delegates"],
        ["Replace credentials", "team:checkout", "group:ops"],
        ["Approve changes", "lee", "pat"],
      ] as const) {
        const row = table.getByRole("row", { name: new RegExp(label) });
        expect(
          within(row)
            .getAllByRole("cell")
            .map((cell) => cell.textContent),
        ).toEqual([before, after]);
      }
      expect(calls("connector.control")).toEqual([]);
      for (const name of [
        "Edit links for team/core",
        "Suspend",
        "Link repositories",
        "Change credentials",
        "Connection access",
        "Connect another",
      ]) {
        expect(screen.queryByRole("button", { name })).toBeNull();
      }
      saved({
        ...host,
        organization: null,
        organizations: [],
        items: [{ ...program(forge), can_remove: false }],
      });
      click(decision);
      await screen.findByText(
        decision === "Approve" ? "Connection approved." : "Connection rejected.",
      );
      expect(calls("connector.control")).toEqual([
        { connection: "yc-main", revision: 8, action: decision.toLowerCase() },
      ]);
      expect(calls("connector.list")).toEqual([{}, {}]);
      expect(document.body.textContent).not.toContain("team/core");
      expect(calls("connector.access")).toEqual([]);
    },
  );

  it("keeps a requested access change separate from current grants until approval", async () => {
    const owner = { ...permissions, delegate: true, manage: true, edit_routes: true, rotate: true };
    const original = connection({}, { permissions: owner, access });
    const host = { ...fixture(program(forge, original)), requires_approval: true };
    const { saved, calls, rpc } = page(host);
    await open("Configure Forge");
    click("Connection access");
    expect(screen.getByText(/access changes take effect only after approval/i)).toBeTruthy();
    change("Who can start runs", "selected");
    change("Allowed people, groups and teams", "team:checkout");
    change("Approve changes", "pat");
    const proposal = { ...access, users: ["team:checkout"], approvers: ["pat"] };
    const pending = connection(
      {},
      {
        permissions: owner,
        access,
        proposed_access: proposal,
        state: "awaiting_approval",
        requested_by: "sam",
        revision: 9,
      },
    );
    saved({ ...host, items: [program(forge, pending)] });
    click("Save access");
    await screen.findByText("Awaiting approval");
    expect(screen.queryByText("Connection access saved.")).toBeNull();
    expect(screen.queryByRole("button", { name: "Approve" })).toBeNull();
    expect(screen.getByRole("row", { name: /Approve changes lee pat/ })).toBeTruthy();
    expect(calls("connector.access")).toEqual([
      { connection: "yc-main", revision: 8, access: proposal },
    ]);
    click("Connection access");
    expect(screen.getByLabelText<HTMLTextAreaElement>("Approve changes").value).toBe("pat");
    expect(
      screen.getByLabelText<HTMLTextAreaElement>("Allowed people, groups and teams").value,
    ).toBe("team:checkout");
    click("Cancel");
    const reviewer = { ...pending, permissions: { ...owner, approve: true } };
    rpc.mockResolvedValueOnce({ ...host, items: [program(forge, reviewer)] });
    click("Reload");
    await screen.findByRole("button", { name: "Approve" });
    expect(screen.queryByRole("button", { name: "Connection access" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Change credentials" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Link repositories" })).toBeNull();
    saved({ ...host, items: [program(forge, { ...original, revision: 10, access: proposal })] });
    click("Approve");
    await screen.findByText("Connection approved.");
    expect(screen.queryByRole("table", { name: "Access changes" })).toBeNull();
    click("Connection access");
    expect(screen.getByLabelText<HTMLTextAreaElement>("Approve changes").value).toBe("pat");
    expect(calls("connector.control")).toEqual([
      { connection: "yc-main", revision: 9, action: "approve" },
    ]);
  });

  it("blocks approval of proposed grants until the reviewer can see current access", async () => {
    const pending = connection(
      {},
      {
        permissions: { ...permissions, approve: true },
        state: "awaiting_approval",
        proposed_access: access,
      },
    );
    const { rpc, calls } = page(fixture(program(forge, pending)));
    await open("Configure Forge");
    expect(screen.getByRole("alert").textContent).toContain("Reload settings");
    expect(button("Approve").disabled).toBe(true);
    expect(calls("connector.control")).toEqual([]);
    rpc.mockResolvedValueOnce(
      fixture(program(forge, { ...pending, access: { ...access, editors: [] } })),
    );
    click("Reload");
    await screen.findByRole("table", { name: "Access changes" });
    expect(button("Approve").disabled).toBe(false);
  });

  it("suspends, resumes and confirms revocation without uninstalling the program", async () => {
    const settings = connection(
      { a: projects(west) },
      { permissions: { ...permissions, manage: true } },
    );
    const host = { ...fixture(program(forge, settings)), can_manage: false, can_install: false };
    const { saved, calls } = page(host);
    await open("Configure Forge");
    expect(screen.queryByRole("button", { name: "Change credentials" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Uninstall Forge" })).toBeNull();
    fireEvent.click(screen.getByText("Connection details"));
    expect(screen.getByText("yc-main")).toBeTruthy();
    expect(screen.getByText(/Keychain/)).toBeTruthy();
    saved({ ...host, items: [program(forge, { ...settings, state: "suspended", revision: 9 })] });
    click("Suspend");
    await screen.findByText("Suspended");
    saved({ ...host, items: [program(forge, { ...settings, revision: 10 })] });
    click("Resume");
    await screen.findByText("Running");
    vi.useFakeTimers();
    click("Revoke connection");
    const warning = screen.getByRole("dialog");
    expect(warning.textContent).toContain("Acme");
    expect(warning.textContent).toContain("program stays installed");
    expect(calls("connector.control")).toHaveLength(2);
    saved({ ...host, items: [program(forge)] });
    confirmAction("Revoke connection");
    await screen.findByText("Connection revoked.");
    expect(calls("connector.control")).toEqual([
      { connection: "yc-main", revision: 8, action: "suspend" },
      { connection: "yc-main", revision: 9, action: "resume" },
      { connection: "yc-main", revision: 10, action: "revoke" },
    ]);
    expect(calls("connector.remove")).toEqual([]);
  });

  it("keeps drafts on cancel and switches only after confirmation, even with identical revisions", async () => {
    const a = connection({ a: projects(west) });
    const b = connection(
      { b: projects(east) },
      {
        id: "yc-second",
        account: "Second",
        permissions: { ...permissions, edit_routes: true },
        policy: { sources: repos.filter(({ id }) => id === "b"), routes: { b: projects(east) } },
      },
    );
    const { dirty, saved, calls } = page(fixture(program({ ...forge, mode: "groups" }, a, b)));
    await open("Configure Forge");
    click("Edit team/core");
    toggle("west / ui");
    click("Apply");
    change("Connection", "yc-second");
    click("Cancel");
    expect(screen.getByLabelText<HTMLSelectElement>("Connection").value).toBe("yc-main");
    expect(screen.getByText("Selected projects · 2 projects")).toBeTruthy();
    vi.useFakeTimers();
    change("Connection", "yc-second");
    confirmAction("Discard changes");
    expect(screen.getByLabelText<HTMLSelectElement>("Connection").value).toBe("yc-second");
    expect(dirty).toHaveBeenLastCalledWith(false);
    expect(screen.queryByText("team/core")).toBeNull();
    expect(screen.queryByRole("button", { name: "Change credentials" })).toBeNull();
    click("Edit team/site");
    toggle("west / ui");
    click("Apply");
    const routes = { b: projects(east, ui) };
    saved(fixture(program({ ...forge, mode: "groups" }, a, connection(routes, b))));
    click("Save changes");
    await screen.findByText("Links saved.");
    expect(calls("connector.configure")).toEqual([
      { connection: "yc-second", revision: 8, routes },
    ]);
    expect(screen.getByLabelText<HTMLSelectElement>("Connection").value).toBe("yc-second");
  });

  it("keeps a conflicted edit until the operator confirms reloading the saved links", async () => {
    const host = fixture(program({ ...forge, mode: "groups" }, connection({ a: projects(west) })));
    const { rpc, calls, dirty } = page(host);
    await open("Configure Forge");
    click("Edit team/core");
    toggle("west / ui");
    click("Apply");
    rpc.mockRejectedValueOnce(
      new YuntaRpcError({
        code: "conflict",
        rule: "connector_revision",
        problem: "This connection changed.",
      }),
    );
    click("Save changes");
    expect((await screen.findByRole("alert")).textContent).toContain("This connection changed");
    expect(button("Save changes").matches(":disabled")).toBe(true);
    expect(dirty).toHaveBeenLastCalledWith(true);
    vi.useFakeTimers();
    click("Reload settings");
    rpc.mockResolvedValueOnce(host);
    confirmAction("Discard and reload");
    await screen.findByText("team/core");
    expect(screen.queryByText("Selected projects · 2 projects")).toBeNull();
    expect(calls("connector.configure")).toHaveLength(1);
    expect(dirty).toHaveBeenLastCalledWith(false);
  });
});
