import fs from "node:fs";
import path from "node:path";
import { expect, type Page } from "@playwright/test";
import type { ConnectorListResult, ConnectorView } from "../src/protocol/generated";
import { githubEvent, rpc, slackRequest, test } from "./connectorHost";
import { accessible } from "./runWindow";

async function connector(page: Page, name = "github"): Promise<ConnectorView> {
  const response = await rpc(page, "connector.list");
  expect(response.error).toBeUndefined();
  const list: ConnectorListResult = response.result;
  const item = list.items.find((item) => item.description.name === name);
  if (!item) throw new Error(`Missing program: ${name}`);
  return item;
}

async function capture(page: Page, project: string, step: string) {
  if (project === "chromium-desktop") await accessible(page);
  const dir = process.env.YUNTA_E2E_SCREENSHOT_DIR;
  if (dir)
    await page.screenshot({
      path: path.join(dir, `${project}-connectors-${step}.png`),
      animations: "disabled",
      scale: "css",
    });
  expect(
    await page.evaluate(() => document.documentElement.scrollWidth - innerWidth),
  ).toBeLessThanOrEqual(1);
}

test("a checked release receives signed requests, survives a restart and leaves linked accounts on removal", async ({
  page,
  host,
}, info) => {
  test.skip(info.project.name !== "chromium-desktop", "Run the process lifecycle once.");
  test.setTimeout(120_000);
  const name = "github";
  const credentials = {
    GITHUB_TOKEN: "sample-access",
    YUNTA_GITHUB_WEBHOOK_SECRET: "sample-signing",
  };
  const root = path.join(host.home, ".yunta/data/connectors/github");
  const send = (method: string, params: Record<string, unknown>) =>
    rpc(page, `connector.${method}`, { name, ...params });
  host.tools.release(name);
  expect((await send("install", { name: "unknown", revision: 0 })).error).toBeDefined();
  expect((await send("install", { name: "/tmp/program", revision: 0 })).error).toBeDefined();
  host.tools.corrupt(true);
  expect((await send("install", { revision: 0 })).error.data.rule).toBe("connector_download");
  expect((await connector(page)).state).toBe("available");
  host.tools.corrupt(false);
  expect(await send("install", { revision: 0 })).toMatchObject({ result: { ok: true } });
  const installed = await connector(page);
  expect(installed.state).toBe("installed");
  const revision = installed.settings?.revision;
  const invalid = await send("check", {
    revision,
    credentials: { ...credentials, GITHUB_TOKEN: "invalid-bearer" },
  });
  expect(invalid.error).toBeTruthy();
  expect(JSON.stringify(invalid)).not.toContain("invalid-bearer");
  const checked = await send("check", { revision, credentials });
  expect(checked.result.sources.map((s: { id: string }) => s.id)).toEqual([
    "acme/shop",
    "acme/tools",
  ]);
  expect((await connector(page)).settings?.account).toBeUndefined();
  const route = { kind: "projects", items: [{ project: "default" }] };
  const saves = await Promise.all(
    ["acme/shop", "acme/shop"].map((id) =>
      send("save", { revision, credentials, routes: { [id]: route } }),
    ),
  );
  expect(saves.filter((result) => result.result?.ok)).toHaveLength(1);
  expect(saves.find((result) => result.error)?.error.data.rule).toBe("connector_revision");
  const running = await connector(page);
  expect(running.state).toBe("running");
  const settings = running.settings;
  if (!settings?.listeners[0]) throw new Error("No listener");
  const { port } = settings.listeners[0];
  expect(settings.listeners[0].received).toBe(false);
  expect(fs.statSync(path.join(root, "settings.json")).mode & 0o077).toBe(0);
  for (const value of Object.values(credentials))
    expect(JSON.stringify(running)).not.toContain(value);
  expect((await githubEvent(port, "ping", {}, "invalid", "invalid")).status).toBe(401);
  expect((await connector(page)).settings?.listeners[0]?.received).toBe(false);
  expect((await githubEvent(port, "ping", {}, "valid")).status).toBe(200);
  expect((await connector(page)).settings?.listeners[0]?.received).toBe(true);
  const link = { bridge: name, account: "alice", subject: "alice" };
  expect(await rpc(page, "identity.link", link)).toMatchObject({ result: link });
  const sender = { id: 10, login: "alice", type: "User" };
  const issue = {
    number: 41,
    title: "Fix the cart",
    body: "Keep the order.",
    labels: [{ name: "ai-ready" }],
    user: sender,
    author_association: "MEMBER",
  };
  const item = { repository: { full_name: "acme/shop" }, sender, issue };
  await githubEvent(port, "issues", { ...item, action: "opened" }, "opening");
  expect((await rpc(page, "run.list")).result.items).toEqual([]);
  const command = {
    ...item,
    action: "created",
    comment: {
      id: 12,
      user: sender,
      author_association: "MEMBER",
      body: "/yunta run fix --project default",
    },
  };
  const event = await githubEvent(port, "issue_comment", command, "command");
  expect(await event.text()).not.toContain("error");
  await githubEvent(port, "issue_comment", command, "command");
  expect((await rpc(page, "run.list")).result.items).toHaveLength(1);
  await host.restart();
  await expect.poll(async () => (await connector(page)).state).toBe("running");
  expect((await connector(page)).settings?.listeners[0]).toMatchObject({ port, received: true });
  expect(
    (
      await send("save", {
        revision: settings.revision,
        credentials: { GITHUB_TOKEN: "wrong" },
        routes: {},
      })
    ).error,
  ).toBeTruthy();
  expect((await connector(page)).state).toBe("running");
  const rotate = { YUNTA_GITHUB_WEBHOOK_SECRET: "sample-replacement" };
  const routes = { "acme/shop": route };
  expect(
    await send("save", { revision: settings.revision, credentials: rotate, routes }),
  ).toMatchObject({
    result: { ok: true },
  });
  const rotated = (await connector(page)).settings;
  expect(rotated?.listeners[0]).toMatchObject({ port, received: false });
  expect(rotated?.listeners[0]?.callback).toEqual(settings.listeners[0].callback);
  expect((await githubEvent(port, "ping", {}, "old-secret")).status).toBe(401);
  expect((await connector(page)).settings?.listeners[0]?.received).toBe(false);
  expect(
    (await githubEvent(port, "ping", {}, "new-secret", rotate.YUNTA_GITHUB_WEBHOOK_SECRET)).status,
  ).toBe(200);
  expect((await connector(page)).settings?.listeners[0]?.received).toBe(true);
  expect(
    await send("save", { revision: rotated?.revision, credentials: {}, routes: {} }),
  ).toMatchObject({
    result: { ok: true },
  });
  const paused = await connector(page);
  expect(paused.state).toBe("paused");
  expect(paused.settings?.listeners).toEqual([]);
  await expect(fetch(`http://127.0.0.1:${port}/healthz`)).rejects.toThrow();
  expect(
    await send("save", { revision: paused.settings?.revision, credentials: {}, routes }),
  ).toMatchObject({
    result: { ok: true },
  });
  const resumed = await connector(page);
  expect(resumed.state).toBe("running");
  expect(resumed.settings?.listeners[0]?.received).toBe(false);
  expect(await send("remove", { revision: resumed.settings?.revision })).toMatchObject({
    result: { ok: true },
  });
  expect((await connector(page)).state).toBe("available");
  expect((await rpc(page, "identity.list", { bridge: name })).result.items).toContainEqual(link);
  expect((await rpc(page, "run.list")).result.items).toHaveLength(1);
  expect(fs.existsSync(path.join(root, "bridges"))).toBe(false);
  expect(fs.readFileSync(path.join(root, "settings.json"), "utf8")).not.toContain("sample-");
  await expect(fetch(`http://127.0.0.1:${port}/healthz`)).rejects.toThrow();
});

test("edit the same links from a repository and a project, save, reopen and uninstall", async ({
  page,
  host,
}, info) => {
  test.setTimeout(90_000);
  host.tools.release("github");
  expect(
    (await rpc(page, "project.add", { name: "mobile", path: host.mobile })).error,
  ).toBeUndefined();
  await page.reload();
  const button = (name: string) => page.getByRole("button", { name, exact: true });
  await expect(button("Install GitHub")).toBeVisible();
  await expect(button("Install Slack")).toBeVisible();
  await expect(button("Install Jira")).toBeVisible();
  await capture(page, info.project.name, "catalog");
  await button("Install GitHub").click();
  await expect(page.getByLabel("Personal access token", { exact: true })).toBeVisible({
    timeout: 20_000,
  });
  await capture(page, info.project.name, "setup");
  await page.getByLabel("Personal access token", { exact: true }).fill("sample-access");
  await page.getByLabel("Webhook secret", { exact: true }).fill("sample-signing");
  await button("Connect GitHub").click();
  await button("Add link").click();
  await button("acme/shop").click();
  const choose = (name: string) => page.getByRole("checkbox", { name, exact: true }).check();
  await choose("default");
  await choose("mobile");
  await capture(page, info.project.name, "projects");
  await button("Apply").click();
  await button("By project").click();
  await button("Edit links for mobile").click();
  await choose("acme/tools");
  await button("Apply").click();
  await button("Save changes").click();
  await expect(button("Configure GitHub")).toBeVisible({ timeout: 20_000 });
  await page.reload();
  await button("Configure GitHub").click();
  await expect(
    page
      .getByRole("list", { name: "Linked repositories" })
      .getByRole("heading", { name: "acme/tools" }),
  ).toBeVisible();
  await capture(page, info.project.name, "linked");
  const { settings } = await connector(page);
  expect(settings?.policy.routes).toEqual({
    "acme/shop": { kind: "projects", items: [{ project: "default" }, { project: "mobile" }] },
    "acme/tools": { kind: "projects", items: [{ project: "mobile" }] },
  });
  expect(settings?.listeners).toHaveLength(2);
  await button("Uninstall GitHub").click();
  await capture(page, info.project.name, "remove");
  await page.getByRole("dialog").getByRole("button", { name: "Uninstall GitHub" }).click();
  await expect(button("Install GitHub")).toBeVisible();
  if (info.project.name === "chromium-desktop") {
    await page.goto(new URL("/settings/appearance", page.url()).href);
    await page.getByLabel("Theme", { exact: true }).selectOption("dark");
    await page.goto(new URL("/settings/connectors", page.url()).href);
    await expect(button("Install GitHub")).toBeVisible();
    await capture(page, info.project.name, "dark");
    await page.setViewportSize({ width: 320, height: 640 });
    await capture(page, info.project.name, "compact");
  }
});

test("channel scopes limit a signed Slack request and only confirmation starts the reviewed projects", async ({
  page,
  host,
}, info) => {
  test.setTimeout(90_000);
  host.tools.release("slack");
  expect(
    (await rpc(page, "project.add", { name: "mobile", path: host.mobile })).error,
  ).toBeUndefined();
  await page.reload();
  const button = (name: string) => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const choose = (name: string) => dialog.getByRole("checkbox", { name, exact: true }).check();
  await button("Install Slack").click();
  await page.getByLabel("Bot token", { exact: true }).fill("sample-bot");
  await page.getByLabel("Signing secret", { exact: true }).fill("signed-requests");
  await button("Connect Slack").click();
  for (const [channel, scope] of [
    ["#support", "projects"],
    ["#company", "all"],
  ] as const) {
    await button("Add channel").click();
    await dialog.getByRole("button", { name: channel, exact: true }).click();
    await dialog.getByLabel("Available projects").selectOption(scope);
    if (scope === "projects") await choose("mobile");
    await dialog.getByRole("button", { name: "Add channel", exact: true }).click();
  }
  await button("Preview #company").click();
  await choose("mobile");
  await choose("default");
  await button("Review").click();
  await expect(dialog.getByText("Review 2 projects")).toBeVisible();
  await capture(page, info.project.name, "preview");
  await button("Done").click();
  await button("Save changes").click();
  await expect(button("Configure Slack")).toBeVisible({ timeout: 20_000 });
  await button("Configure Slack").click();
  await expect(page.getByText("Acme (yunta)", { exact: true })).toBeVisible();
  await capture(page, info.project.name, "channels");
  const { settings, state } = await connector(page, "slack");
  expect(state).toBe("running");
  expect(settings?.policy.routes).toEqual({
    "T01/C01": { kind: "projects", items: [{ project: "mobile" }] },
    "T01/C02": { kind: "all" },
  });
  expect(settings?.listeners).toHaveLength(1);
  const port = settings?.listeners[0]?.port;
  if (!port) throw new Error("Missing shared listener");
  const link = { bridge: "slack", account: "T01/U02", subject: "alice" };
  expect(await rpc(page, "identity.link", link)).toMatchObject({ result: link });
  const interact = (payload: Record<string, unknown>) =>
    slackRequest(port, {
      payload: JSON.stringify({
        team: { id: "T01" },
        user: { id: "U02", team_id: "T01" },
        ...payload,
      }),
    });
  const request = async (channel: string) => {
    const count = host.tools.modals.length;
    const offer = await slackRequest(port, {
      team_id: "T01",
      channel_id: channel,
      user_id: "U02",
      command: "/yunta",
      trigger_id: `ask-${channel}`,
      text: "run fix check the cart",
    });
    expect(offer.response_type).toBe("ephemeral");
    const action = offer.blocks.find((b: { elements?: unknown }) => b.elements)?.elements[0];
    await interact({
      type: "block_actions",
      channel: { id: channel },
      trigger_id: `open-${channel}`,
      actions: [action],
    });
    await expect.poll(() => host.tools.modals.length).toBe(count + 1);
    const modal = host.tools.modals[count];
    if (!modal) throw new Error("Missing private picker");
    const id = `VROOT${count + 1}`;
    const view = { ...modal.view, id, root_view_id: id };
    const picker = view.blocks.find((b) => b.element?.type === "multi_external_select");
    if (!picker?.element) throw new Error("Missing project picker");
    const {
      block_id,
      element: { action_id },
    } = picker;
    const { options } = await interact({
      type: "block_suggestion",
      view,
      block_id,
      action_id,
      value: "",
    });
    return { options, view, block_id, action_id };
  };
  const support = await request("C01");
  expect(support.options).toMatchObject([{ text: { text: "mobile" } }]);
  const { options, view, block_id, action_id } = await request("C02");
  expect(options).toMatchObject([{ text: { text: "default" } }, { text: { text: "mobile" } }]);
  const values = {
    [block_id]: { [action_id]: { type: "multi_external_select", selected_options: options } },
  };
  const review = await interact({ type: "view_submission", view: { ...view, state: { values } } });
  expect(review.response_action).toBe("push");
  for (const project of ["mobile", "default"])
    expect(JSON.stringify(review.view.blocks)).toContain(project);
  const runs = async () => (await rpc(page, "run.list")).result.items;
  expect(await runs()).toEqual([]);
  const confirm = {
    type: "view_submission",
    view: { ...review.view, id: "VREVIEW", root_view_id: view.id, previous_view_id: view.id },
  };
  expect((await interact(confirm)).response_action).toBe("clear");
  await interact(confirm);
  await expect.poll(async () => (await runs()).length).toBe(2);
  expect((await connector(page, "slack")).settings?.listeners[0]?.received).toBe(true);
  await expect(page.getByText("Delivery verified")).toBeVisible({ timeout: 15_000 });
});

test("Jira keeps credentials on the original site and links only a discovered project", async ({
  page,
  host,
}, info) => {
  test.skip(info.project.name !== "chromium-desktop", "Run the site boundary check once.");
  test.setTimeout(90_000);
  host.tools.release("jira");
  const button = (name: string) => page.getByRole("button", { name, exact: true });
  await button("Install Jira").click();
  for (const [label, value] of Object.entries({
    "Jira Cloud site": "https://acme.atlassian.net",
    "Account email": "helper@example.com",
    "API token": "example-token",
    "Webhook secret": "example-signing",
  }))
    await page.getByLabel(label, { exact: true }).fill(value);
  await button("Connect Jira").click();
  await button("Add link").click();
  await button("Website (WEB)").click();
  await page.getByRole("checkbox", { name: "default", exact: true }).check();
  await button("Apply").click();
  await button("Save changes").click();
  await expect(button("Configure Jira")).toBeVisible({ timeout: 20_000 });
  const { settings, state } = await connector(page, "jira");
  expect(settings?.account).toBe("acme.atlassian.net (Yunta Bot)");
  expect(state).toBe("running");
  expect(settings?.policy.routes).toEqual({
    "acme.atlassian.net/WEB": { kind: "projects", items: [{ project: "default" }] },
  });
  for (const url of ["https://other.atlassian.net", "https://example.org"]) {
    const answer = await rpc(page, "connector.save", {
      name: "jira",
      revision: settings?.revision,
      credentials: { YUNTA_JIRA_URL: url },
      routes: {},
    });
    expect(answer.error.data.rule).toBe("connector_settings");
  }
  expect((await connector(page, "jira")).settings).toEqual(settings);
});
