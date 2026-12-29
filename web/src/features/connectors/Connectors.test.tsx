// @vitest-environment jsdom
// @vitest-environment-options {"url":"https://yunta.example.test/"}
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CONFIRM_ARM_DELAY_MS } from "../../lib/ui-helpers";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type {
  ConnectorDescription,
  ConnectorListResult,
  ConnectorScope,
  ConnectorSource,
  ConnectorState,
  ConnectorTarget,
} from "../../protocol/generated";
import { Connectors } from "./Connectors";

const tracker: ConnectorDescription = {
  name: "tracker",
  title: "Tracker",
  description: "Take requests from issues.",
  help: "https://example.test/help",
  permission: "Read issues and reply to comments.",
  mode: "links",
  source: "repository",
  sources: "repositories",
  endpoints: [{ label: "Events", path: "/events" }],
  fields: [
    { kind: "secret", key: "TOKEN", label: "Access token", hint: "Use a dedicated account." },
    {
      kind: "secret",
      key: "SIGNATURE",
      label: "Signing secret",
      hint: "Copy the value from the app.",
    },
  ],
};
const chat: ConnectorDescription = {
  ...tracker,
  name: "chat",
  title: "Chat",
  mode: "groups",
  source: "channel",
  sources: "channels",
};
const west = { workspace: "west", project: "api" };
const east = { workspace: "east", project: "api" };
const ui = { workspace: "west", project: "ui" };
const repos: ConnectorSource[] = [
  { id: "a", title: "team/core", facts: {} },
  { id: "b", title: "team/site", facts: {} },
  { id: "c", title: "team/app", facts: {} },
];

function fixture(
  state: ConnectorState,
  routes: Record<string, ConnectorScope> = {},
  description = tracker,
): ConnectorListResult {
  const saved = state !== "installed" && state !== "available";
  return {
    can_manage: true,
    remote: true,
    supported: true,
    catalog: {
      targets: [west, east, ui],
      teams: [
        { id: "engineering", name: "Engineering", targets: [west, east] },
        { id: "design", name: "Design", targets: [west, ui] },
      ],
    },
    items: [
      {
        description,
        state,
        settings: {
          revision: 8,
          listeners: [],
          account: saved ? "bot" : null,
          policy: { routes, sources: saved ? repos : [] },
        },
      },
    ],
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
  return { rpc, dirty, accounts, calls, unmount: view.unmount, rerender: view.rerender };
}

const button = (name: string) => screen.getByRole<HTMLButtonElement>("button", { name });
const click = (name: string) => fireEvent.click(button(name));
const open = async (name: string) => fireEvent.click(await screen.findByRole("button", { name }));
const change = (name: string, value: string) =>
  fireEvent.change(screen.getByLabelText(name), { target: { value } });
const toggle = (name: string) => fireEvent.click(screen.getByRole("checkbox", { name }));
const projects = (...items: ConnectorTarget[]): ConnectorScope => ({ kind: "projects", items });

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

describe("Connectors", () => {
  it("shows the missing side of a link and lets the operator refresh sources", async () => {
    const host = fixture("paused");
    host.catalog = { targets: [], teams: [] };
    const { rpc } = page(host);
    await open("Configure Tracker");
    expect(screen.getByText(/Add a project in Yunta/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Add link" })).toBeNull();
    rpc.mockResolvedValueOnce(fixture("paused"));
    click("Reload");
    await screen.findByText(/Choose a repository/);
    rpc.mockResolvedValueOnce({ account: "bot", sources: [] });
    click("Refresh repositories");
    await screen.findByText(/No repositories found/);
    click("By project");
    expect(screen.queryByRole("button", { name: "Add link" })).toBeNull();
    rpc.mockResolvedValueOnce({ account: "bot", sources: repos });
    click("Refresh repositories");
    await screen.findByRole("button", { name: "Add link" });
  });

  it("keeps an unavailable workspace project visible in both directions until removal", async () => {
    const old = { workspace: "archived", project: "api" };
    const { rpc, calls } = page(
      fixture("running", { a: projects(old, east), b: projects(old, west) }),
    );
    await open("Configure Tracker");
    expect(screen.getByRole("alert").textContent).toContain("destinations are unavailable");
    click("By project");
    expect(screen.getByText("archived / api")).toBeTruthy();
    click("Remove archived / api");
    expect(screen.queryByRole("alert")).toBeNull();
    const routes = { a: projects(east), b: projects(west) };
    rpc.mockResolvedValueOnce({ ok: true }).mockResolvedValueOnce(fixture("running", routes));
    click("Save changes");
    await screen.findByText("Tracker settings saved.");
    expect(calls("connector.save")).toEqual([
      { name: "tracker", revision: 8, credentials: {}, routes },
    ]);
  });

  it("copies the selected listener path and distinguishes a received delivery from a running process", async () => {
    const host = fixture(
      "stopped",
      { a: projects(west), b: projects(east) },
      {
        ...tracker,
        endpoints: [...tracker.endpoints, { label: "Responses", path: "/responses" }],
      },
    );
    host.items[0]?.settings?.listeners.push(
      { source: "a", port: 8432, running: false, received: true },
      { source: "b", port: 8433, running: true, received: false },
    );
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    page(host);
    await open("Review Tracker");
    expect(screen.getByText("Delivery pending").parentElement?.textContent).toContain("Running");
    expect(screen.getByText("Delivery verified").parentElement?.textContent).toContain("Stopped");
    click("Copy Responses address for team/site");
    await screen.findByText("Copied", { selector: "button" });
    expect(writeText).toHaveBeenCalledWith("http://127.0.0.1:8433/responses");
  });

  it("copies the public address and refreshes delivery without replacing a credential draft", async () => {
    const pending = fixture("running", { a: projects(west) });
    const listener = {
      source: "a",
      port: 8432,
      running: true,
      received: false,
      callback: "/hooks/tracker/link",
    };
    pending.items[0]?.settings?.listeners.push(listener);
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    const { rpc, dirty } = page(pending);
    await screen.findByRole("button", { name: "Configure Tracker" });
    vi.useFakeTimers();
    click("Configure Tracker");
    click("Copy Events address for team/core");
    await act(async () => vi.advanceTimersByTimeAsync(0));
    expect(screen.getByText("Copied", { selector: "button" })).toBeTruthy();
    expect(writeText).toHaveBeenCalledWith("https://yunta.example.test/hooks/tracker/link/events");
    expect(document.body.textContent).not.toContain("127.0.0.1");
    click("Change credentials");
    change("Access token", "unsaved");
    const changed = fixture("running", { a: projects(west) });
    const settings = changed.items[0]?.settings;
    if (!settings) throw new Error("Missing fixture");
    settings.revision++;
    settings.listeners.push({ ...listener, received: true });
    rpc.mockResolvedValueOnce(changed);
    await act(async () => window.dispatchEvent(new Event("focus")));
    expect(screen.queryByText("Delivery verified")).toBeNull();
    settings.revision--;
    rpc.mockResolvedValueOnce(changed);
    await act(async () => vi.advanceTimersByTimeAsync(10_000));
    expect(screen.getByText("Delivery verified")).toBeTruthy();
    expect(screen.getByLabelText<HTMLInputElement>("Access token").value).toBe("unsaved");
    expect(dirty).toHaveBeenLastCalledWith(true);
    const count = rpc.mock.calls.length;
    await act(async () => vi.advanceTimersByTimeAsync(60_000));
    expect(rpc.mock.calls).toHaveLength(count);
  });

  it("keeps an unreadable connector separate from programs that can still be installed", async () => {
    const host = fixture("unavailable");
    host.items = [
      { description: tracker, state: "unavailable" },
      { description: chat, state: "available" },
    ];
    const { calls } = page(host);
    await open("Review Tracker");
    expect(screen.getByText(/can’t read the saved settings/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Uninstall Tracker" })).toBeNull();
    click("Connectors");
    expect(button(`Install ${chat.title}`).disabled).toBe(false);
    expect(calls("connector.install")).toEqual([]);
  });

  it("retries only the list if a write succeeds and the subsequent reload fails", async () => {
    const { rpc, calls } = page(fixture("available"));
    rpc
      .mockResolvedValueOnce({ ok: true })
      .mockRejectedValueOnce(new Error("The host is offline."));
    await open("Install Tracker");
    expect((await screen.findByRole("alert")).textContent).toContain("offline");
    expect(screen.getByText("Tracker installed.")).toBeTruthy();
    rpc.mockResolvedValueOnce(fixture("installed"));
    click("Retry");
    await screen.findByRole("button", { name: "Connect Tracker" });
    expect(calls("connector.install")).toHaveLength(1);
    expect(calls("connector.list")).toHaveLength(3);
  });

  it("lets an operator discard a credential edit without checking, saving or leaving the dirty guard armed", async () => {
    const { rpc, dirty } = page(fixture("paused"));
    await open("Configure Tracker");
    click("Change credentials");
    change("Access token", "discard-me");
    vi.useFakeTimers();
    click("Connectors");
    confirmAction("Discard changes");
    expect(button("Configure Tracker")).toBe(document.activeElement);
    expect(dirty).toHaveBeenLastCalledWith(false);
    click("Configure Tracker");
    click("Change credentials");
    expect(screen.getByLabelText<HTMLInputElement>("Access token").value).toBe("");
    expect(rpc).toHaveBeenCalledOnce();
  });

  it("keeps inaccessible sources until explicitly removed and saves only the replacement field", async () => {
    const { rpc, calls, dirty } = page(fixture("running", { a: projects(west) }));
    await open("Configure Tracker");
    click("Change credentials");
    change("Access token", "replacement");
    expect(screen.queryByRole("button", { name: "Save changes" })).toBeNull();
    rpc.mockResolvedValueOnce({ account: "new-bot", sources: repos.slice(1) });
    click("Continue");
    expect((await screen.findByRole("alert")).textContent).toContain("can’t access");
    expect(button("Save changes").disabled).toBe(true);
    expect(calls("connector.check")).toEqual([
      { name: "tracker", revision: 8, credentials: { TOKEN: "replacement" } },
    ]);
    expect(calls("connector.save")).toHaveLength(0);
    click("Change credentials");
    change("Access token", "fresh");
    expect(screen.queryByRole("button", { name: "Save changes" })).toBeNull();
    rpc.mockResolvedValueOnce({ account: "other-bot", sources: [] });
    click("Continue");
    await screen.findByText("other-bot");
    click("Remove team/core");
    rpc.mockResolvedValueOnce({ ok: true }).mockResolvedValueOnce(fixture("paused"));
    click("Save changes");
    expect(await screen.findByText("Paused")).toBeTruthy();
    expect(calls("connector.save")).toEqual([
      { name: "tracker", revision: 8, credentials: { TOKEN: "fresh" }, routes: {} },
    ]);
    expect(dirty).toHaveBeenLastCalledWith(false);
  });

  it("keeps the draft on Back and reports conflicts without retrying or exposing private data", async () => {
    const { rpc, dirty, calls } = page(fixture("installed"));
    await open("Set up Tracker");
    change("Access token", "private-input");
    change("Signing secret", "private-signature");
    click("Connectors");
    expect(screen.getByRole("dialog", { name: "Discard unsaved changes?" })).toBeTruthy();
    click("Cancel");
    expect(screen.getByLabelText<HTMLInputElement>("Access token").value).toBe("private-input");
    rpc.mockRejectedValueOnce(
      new YuntaRpcError({
        code: "conflict",
        rule: "connector_revision",
        problem: "Someone else saved the connector with private-input.",
        fault_id: "private-signature",
        data: { token: "private-input" },
      }),
    );
    click("Connect Tracker");
    expect((await screen.findByRole("alert")).textContent).toContain("state changed");
    expect(button("Connect Tracker").matches(":disabled")).toBe(true);
    click("Technical details");
    expect(document.body.textContent).not.toContain("private-input");
    expect(document.body.textContent).not.toContain("private-signature");
    expect(dirty).toHaveBeenLastCalledWith(true);
    vi.useFakeTimers();
    click("Reload settings");
    rpc.mockResolvedValueOnce(fixture("paused"));
    confirmAction("Discard and reload");
    await screen.findByText("bot");
    expect(dirty).toHaveBeenLastCalledWith(false);
    expect(calls("connector.save")).toHaveLength(1);
  });

  it("updates a mismatched release and confirms the impact before uninstalling", async () => {
    const { rpc, calls } = page(fixture("needs_update"));
    await open("Review Tracker");
    expect(screen.queryByRole("button", { name: "Save changes" })).toBeNull();
    const stopped = fixture("stopped", { a: projects(west) });
    if (stopped.items[0]?.settings) stopped.items[0].settings.revision = 9;
    rpc.mockResolvedValueOnce({ ok: true }).mockResolvedValueOnce(stopped);
    click("Update Tracker");
    await screen.findByRole("button", { name: "Save and restart" });
    expect(calls("connector.install")).toEqual([{ name: "tracker", revision: 8 }]);
    vi.useFakeTimers();
    click("Uninstall Tracker");
    const warning = screen.getByRole("dialog");
    expect(warning.textContent).toContain("everyone on this server");
    expect(warning.textContent).toContain("Run history and linked accounts stay");
    expect(calls("connector.remove")).toHaveLength(0);
    rpc.mockResolvedValueOnce({ ok: true }).mockResolvedValueOnce(fixture("available"));
    confirmAction("Uninstall Tracker");
    await screen.findByRole("button", { name: "Install Tracker" });
    expect(calls("connector.remove")).toEqual([{ name: "tracker", revision: 9 }]);
    expect(calls("identity.unlink")).toEqual([]);
  });

  it("offers read-only status and an admin request without disclosing settings", async () => {
    const host = fixture("running", { a: projects(west) });
    host.can_manage = false;
    host.items.push({ description: chat, state: "available" });
    const { rpc } = page(host);
    await open("Ask admin Chat");
    expect(screen.getByText(/Please install the Chat connector/)).toBeTruthy();
    click("Done");
    click("View Tracker");
    expect(screen.getByText("Running")).toBeTruthy();
    expect(screen.queryByText("bot")).toBeNull();
    expect(screen.queryByText("team/core")).toBeNull();
    expect(screen.queryByRole("button", { name: "Uninstall Tracker" })).toBeNull();
    expect(rpc).toHaveBeenCalledOnce();
  });

  it("sends external and unsupported installations to the operator", async () => {
    const host = fixture("external");
    host.supported = false;
    host.can_manage = false;
    host.items.push({ description: chat, state: "available" });
    const { rpc } = page(host);
    await open("Manage Tracker");
    expect(screen.getByText("yunta bridge tracker --help")).toBeTruthy();
    expect(screen.queryByText("Running")).toBeNull();
    expect(screen.queryByRole("button", { name: "Uninstall Tracker" })).toBeNull();
    click("Connectors");
    click("Set up Chat");
    expect(screen.getByText("yunta bridge install chat")).toBeTruthy();
    expect(screen.getByRole<HTMLAnchorElement>("link", { name: "Chat setup guide" }).href).toBe(
      chat.help,
    );
    expect(rpc).toHaveBeenCalledOnce();
  });

  it("refreshes using saved credentials and aborts an outstanding check on unmount", async () => {
    const { rpc, calls, unmount, rerender, accounts, dirty } = page({
      ...fixture("paused"),
      remote: false,
    });
    expect(await screen.findByText(/while it’s awake/)).toBeTruthy();
    click("Configure Tracker");
    rpc.mockResolvedValueOnce({ account: "bot", sources: repos.slice(1) });
    click("Refresh repositories");
    await screen.findByText(/Sources refreshed/);
    expect(calls("connector.check")).toEqual([{ name: "tracker", revision: 8, credentials: {} }]);
    click("Add link");
    expect(screen.queryByRole("button", { name: "team/core" })).toBeNull();
    click("Cancel");
    click("Change credentials");
    change("Signing secret", "new-signature");
    rpc.mockImplementationOnce(() => new Promise(() => {}));
    click("Continue");
    expect(button("Connectors").disabled).toBe(true);
    expect(dirty).toHaveBeenLastCalledWith(true);
    const signal = rpc.mock.calls.at(-1)?.[2]?.signal;
    rerender(<Connectors onDirtyChange={(value) => dirty(value)} onAccounts={accounts} />);
    expect(signal?.aborted).toBe(false);
    unmount();
    expect(signal?.aborted).toBe(true);
    expect(dirty).toHaveBeenLastCalledWith(false);
    expect(calls("connector.save")).toEqual([]);
  });
  it("installs at the listed revision and connects once, with no destinations until the first link is saved", async () => {
    const { rpc, calls, dirty, accounts } = page(fixture("available"));
    rpc.mockResolvedValueOnce({ ok: true }).mockResolvedValueOnce(fixture("installed"));
    await open("Install Tracker");
    const token = await screen.findByLabelText<HTMLInputElement>("Access token");
    expect(calls("connector.install")).toEqual([{ name: "tracker", revision: 8 }]);
    expect(token.type).toBe("password");
    expect(screen.queryByRole("button", { name: "Add link" })).toBeNull();
    change("Access token", "private-input");
    change("Signing secret", "signing-input");
    expect(dirty).toHaveBeenLastCalledWith(true);
    rpc.mockResolvedValueOnce({ ok: true }).mockResolvedValueOnce(fixture("paused"));
    click("Connect Tracker");
    expect(await screen.findByText(/Choose a repository and its Yunta projects/)).toBeTruthy();
    expect(calls("connector.check")).toEqual([]);
    expect(calls("connector.save")).toEqual([
      {
        name: "tracker",
        revision: 8,
        credentials: { TOKEN: "private-input", SIGNATURE: "signing-input" },
        routes: {},
      },
    ]);
    expect(dirty).toHaveBeenLastCalledWith(false);
    expect(screen.queryByLabelText("Access token")).toBeNull();
    expect(screen.queryByText("Delivery verified")).toBeNull();
    click("Add link");
    change("Search repositories", "core");
    expect(screen.queryByRole("button", { name: "team/site" })).toBeNull();
    click("team/core");
    toggle("west / api");
    click("Apply");
    const running = fixture("running", { a: projects(west) });
    running.items[0]?.settings?.listeners.push({
      source: "a",
      port: 8453,
      running: true,
      received: false,
    });
    rpc.mockResolvedValueOnce({ ok: true }).mockResolvedValueOnce(running);
    click("Save changes");
    await open("Configure Tracker");
    expect(await screen.findByRole("link", { name: "Set up delivery" })).toBeTruthy();
    expect(screen.getByText("http://127.0.0.1:8453/events")).toBeTruthy();
    expect(calls("connector.save")[1]).toEqual({
      name: "tracker",
      revision: 8,
      credentials: {},
      routes: { a: projects(west) },
    });
    click("Linked accounts");
    expect(accounts).toHaveBeenCalledOnce();
  });

  it("edits one set of links from either side and previews only the current scope", async () => {
    const { rpc, calls } = page(fixture("running", { a: projects(west, east), b: projects(west) }));
    await open("Configure Tracker");
    click("By project");
    click("Edit links for west / api");
    toggle("team/core");
    toggle("team/app");
    click("Apply");
    click("By repository");
    click("Edit links for team/app");
    expect(screen.getByRole<HTMLInputElement>("checkbox", { name: "west / api" }).checked).toBe(
      true,
    );
    toggle("west / ui");
    click("Apply");
    rpc.mockResolvedValueOnce({ targets: [east] });
    click("Preview team/core");
    await screen.findByRole("checkbox", { name: "east / api" });
    expect(screen.queryByRole("checkbox", { name: "west / api" })).toBeNull();
    toggle("east / api");
    click("Review");
    expect(screen.getByText(/Preview only/)).toBeTruthy();
    click("Done");
    expect(calls("connector.preview")).toEqual([projects(east)]);
    expect(calls("connector.save")).toEqual([]);
    const routes = { a: projects(east), b: projects(west), c: projects(west, ui) };
    rpc.mockResolvedValueOnce({ ok: true }).mockResolvedValueOnce(fixture("running", routes));
    click("Save changes");
    await screen.findByText("Tracker settings saved.");
    expect(calls("connector.save")).toEqual([
      { name: "tracker", revision: 8, credentials: {}, routes },
    ]);
    expect(rpc.mock.calls.map(([name]) => name)).toEqual([
      "connector.list",
      "connector.preview",
      "connector.save",
      "connector.list",
    ]);
  });

  it("counts overlapping teams once and finds a workspace project among 120 choices", async () => {
    const host = fixture("running", { a: { kind: "all" } }, chat);
    const channels = host.items[0]?.settings?.policy;
    if (channels) channels.sources = repos.map(({ id }) => ({ id, title: `#${id}`, facts: {} }));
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
    await screen.findByText("Chat settings saved.");
    expect(calls("connector.save")).toEqual([
      {
        name: "chat",
        revision: 8,
        credentials: {},
        routes: {
          a: { kind: "teams", items: ["engineering", "design"] },
          b: projects(west, { workspace: "east", project: "project-120" }),
          c: { kind: "all" },
        },
      },
    ]);
  });
});
