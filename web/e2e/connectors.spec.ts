import { execFileSync } from "node:child_process";
import { createHmac } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { expect, type Page } from "@playwright/test";
import type { ConnectorListResult, ConnectorScope, ConnectorView } from "../src/protocol/generated";
import { type ConnectorHost, githubEvent, rpc, slackRequest, test } from "./connectorHost";
import { consentRedirect, jira, slack, slackScope } from "./connectorProviders";
import { YUNTA_BIN } from "./daemon";
import { accessible } from "./runWindow";

function checkout(root: string, url: string) {
  // Git reports a hosted fetch URL. Every pushed branch stays in the fixture.
  const mirror = `${root}.git`;
  const git = (...args: string[]) => execFileSync("git", args, { cwd: root });
  git("init", "--bare", "-q", mirror);
  git("config", "protocol.https.allow", "never");
  git("config", "protocol.ssh.allow", "never");
  git("remote", "add", "origin", url);
  git("remote", "set-url", "--push", "origin", mirror);
}

async function connector(
  page: Page,
  name = "github",
  organization?: string,
): Promise<ConnectorView> {
  const response = await rpc(page, "connector.list", organization ? { organization } : {});
  expect(response.error).toBeUndefined();
  const list: ConnectorListResult = response.result;
  const item = list.items.find((item) => item.description.name === name);
  if (!item) throw new Error(`Missing program: ${name}`);
  return item;
}

async function connection(page: Page, name = "github") {
  const { connections } = await connector(page, name);
  if (connections.length !== 1 || !connections[0])
    throw new Error(`Expected one ${name} connection`);
  return connections[0];
}

async function revoke(page: Page) {
  const name = "Revoke connection";
  await page.getByRole("button", { name, exact: true }).click();
  await page.getByRole("dialog").getByRole("button", { name, exact: true }).click();
  // The daemon releases each listener's grant before it removes the account.
  await expect(page.getByRole("dialog")).toHaveCount(0, { timeout: 20_000 });
  await expect(page.getByText("Connection revoked.", { exact: true })).toBeVisible();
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

async function incomingRequests(page: Page) {
  const section = page
    .locator("details")
    .filter({ has: page.getByText("Incoming requests", { exact: true }) });
  const toggle = section.locator("summary");
  await expect(toggle).toBeVisible();
  if ((await section.getAttribute("open")) === null) await toggle.click();
  return section;
}

async function chooseProvider(page: Page) {
  await page.getByRole("button", { name: "Choose provider", exact: true }).click();
  const review = page.getByRole("dialog", { name: "Choose pull request provider" });
  await review.getByRole("radio", { name: /^GitHub/ }).check();
  await review.getByRole("button", { name: "Save provider" }).click();
  await expect(review).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Change provider" })).toBeVisible();
}

async function openProject(page: Page, project = "default", from = "View projects") {
  const name = from === "Projects" ? "Back to projects" : from;
  await page.getByRole("link", { name, exact: true }).click();
  await page.locator(`a[href*="project=${encodeURIComponent(project)}"]`).click();
  await expect(page.getByRole("region", { name: "Pull requests", exact: true })).toBeVisible();
}

async function confirmDelivery(page: Page, repository: string, captureIn?: string) {
  const section = page.getByRole("region", { name: "Pull requests", exact: true });
  await expect(section.getByText(repository, { exact: true })).toBeVisible();
  await section.getByRole("button", { name: "Enable pull requests" }).click();
  const dialog = page.getByRole("dialog", { name: "Enable pull requests?" });
  await expect(dialog.getByText(repository, { exact: true })).toBeVisible();
  if (captureIn) await capture(page, captureIn, "project-confirm");
  await dialog.getByRole("button", { name: "Enable pull requests" }).click();
  await expect(dialog).toHaveCount(0);
  await expect(section.getByText("Enabled", { exact: true })).toBeVisible();
}

test("a run follows CI only while its repository is connected in Settings", async ({
  page,
  host,
}, info) => {
  test.skip(info.project.name !== "chromium-desktop", "Run the process lifecycle once.");
  test.setTimeout(120_000);
  const name = "github";
  const repo = path.join(path.dirname(host.home), "shop");
  const workflow = ".yunta/workflows/track.yaml";
  checkout(repo, "https://github.com/acme/shop.git");
  fs.writeFileSync(
    path.join(repo, workflow),
    `version: 1
defaults:
  on_failure: {"*": ask}
nodes:
  change: {kind: command, permissions: edit, scope: tree, script: "echo checked >> result"}
  publish: {kind: pull_request, after: [change], title: Check the report, draft: true}
  prepare: {kind: pull_request, after: [publish], set: {draft: false}}
  watch:
    kind: gate
    after: [prepare]
    external: pull_request
    options: [{id: green, on: ci_passed}, {id: closed}, {id: merged}]
`,
  );
  execFileSync("git", ["add", "--", workflow], { cwd: repo });
  execFileSync("git", ["commit", "-qm", "Follow the pull request"], { cwd: repo });
  fs.writeFileSync(
    path.join(host.home, ".yunta/config.yaml"),
    "prices: { source: off }\nforge: { poll: 0s }\n",
    { mode: 0o600 },
  );
  host.tools.forge.enable(repo);
  host.tools.release(name);
  await host.restart();
  expect(await rpc(page, "connector.install", { name, revision: 0 })).toMatchObject({
    result: { ok: true },
  });
  const { revision } = await connector(page);
  const authorized = await rpc(page, "connector.authorize", {
    name,
    revision,
    credentials: host.tools.github,
  });
  expect(authorized.result).toMatchObject({ kind: "connected" });
  const link = async (active: boolean) => {
    const account = await connection(page);
    const routes: Record<string, ConnectorScope> = active
      ? { "123": { kind: "projects", items: [{ project: "default" }] } }
      : {};
    const saved = await rpc(page, "connector.configure", {
      connection: account.id,
      revision: account.revision,
      routes,
    });
    expect(saved).toMatchObject({ result: { ok: true } });
  };
  const delivery = async () =>
    (await rpc(page, "connector.delivery", { project: "default" })).result;
  await link(true);
  expect(await delivery()).toMatchObject({
    source: "unset",
    connection: { kind: "unlinked" },
    editor: { needs_connection: false, project: { granted: false } },
  });
  await link(false);
  await page.goto(new URL("/settings/project", page.url()).href);
  await page.getByRole("link", { name: "Choose provider", exact: true }).click();
  await chooseProvider(page);
  expect((await delivery()).connection.kind).toBe("available");
  await openProject(page);
  await confirmDelivery(page, "acme/shop");
  expect(await delivery()).toMatchObject({
    source: "selected",
    provider: { name },
    connection: { kind: "connected" },
  });
  expect((await connection(page)).policy.routes).toEqual({});
  // A local CLI can register the same folder under a different project name.
  expect((await rpc(page, "project.add", { name: "shop", path: repo })).error).toBeUndefined();
  const start = await rpc(page, "run.start", { workflow: "track" });
  expect(start).toMatchObject({ result: { status: "waiting", pull_request: { number: 42 } } });
  const run_id = start.result.id;
  const sync = () => rpc(page, "run.sync", { run_id });
  expect(await sync()).toMatchObject({
    result: {
      status: "waiting",
      decisions: [{ kind: "pull_request", pull_request_wait: "Waits until CI passes" }],
    },
  });
  await page.goto(new URL(`/runs/${run_id}`, page.url()).href);
  await expect(page.getByText("Waits until CI passes", { exact: true }).first()).toBeVisible();
  await expect(page.getByText("Waiting for an approver", { exact: true })).toHaveCount(0);
  const notify = async (delivery: string) => {
    const port = (await connection(page)).listeners[0]?.port;
    if (!port) throw new Error("Missing repository listener");
    const branch = { repo: { id: 123 } };
    const event = {
      action: "completed",
      installation: { id: 73 },
      sender: { login: "github-actions[bot]" },
      repository: { id: 123, full_name: "acme/shop", html_url: "https://github.com/acme/shop" },
      check_run: {
        conclusion: "success",
        pull_requests: [
          {
            number: 42,
            url: "https://api.github.com/repos/acme/shop/pulls/42",
            head: branch,
            base: branch,
          },
        ],
      },
    };
    const response = await githubEvent(port, "check_run", event, delivery);
    expect(await response.json()).toEqual({ ok: true, notified: true });
  };
  const get = async () => (await rpc(page, "run.get", { run_id })).result;
  const initialReads = host.tools.forge.observations;
  await notify("one-check-passes");
  await expect
    .poll(() => host.tools.forge.observations, { timeout: 20_000 })
    .toBeGreaterThan(initialReads);
  expect((await get()).status).toBe("waiting");
  await page.goto(new URL("/settings/delivery", page.url()).href);
  await page.getByRole("button", { name: "Change provider" }).click();
  const review = page.getByRole("dialog");
  await review.getByText("1 active run with pull requests").click();
  await expect(review.getByRole("link", { name: /default #42/ })).toHaveAttribute(
    "href",
    `/runs/${run_id}`,
  );
  await review.getByRole("radio", { name: /^Off/ }).check();
  await capture(page, info.project.name, "review-off");
  await review.getByRole("button", { name: "Turn off" }).click();
  await expect(review).toHaveCount(0);
  expect((await delivery()).source).toBe("disabled");
  const pausedAt = host.tools.forge.observations;
  expect((await sync()).error.data.rule).toBe("forge_binding_changed");
  expect(host.tools.forge.observations).toBe(pausedAt);
  await openProject(page, "default", "Manage project access");
  await expect(page.getByRole("button", { name: "Remove saved access" })).toBeVisible();
  await page.goto(new URL("/settings/delivery", page.url()).href);
  await page.getByRole("button", { name: "Choose provider" }).click();
  await review.getByRole("radio", { name: /^GitHub/ }).check();
  await review.getByRole("button", { name: "Save provider" }).click();
  await expect(review).toHaveCount(0);
  expect((await delivery()).source).toBe("selected");
  expect((await sync()).result.status).toBe("waiting");
  // Receiving work can change independently from permission to publish and follow.
  await link(true);
  await expect.poll(host.tools.githubScopes).toEqual(["acme", "acme/shop"]);
  await link(false);
  await expect.poll(host.tools.githubScopes).toEqual(["acme"]);
  expect((await sync()).result.status).toBe("waiting");
  const permission = await delivery();
  expect(
    await rpc(page, "connector.set_delivery", {
      project: "default",
      expected: permission.editor.revision,
      choice: { kind: "disable_project" },
    }),
  ).toMatchObject({ result: { ok: true } });
  host.tools.forge.ci = "SUCCESS";
  const reads = host.tools.forge.observations;
  expect((await sync()).error.data.rule).toBe("forge_auth_refused");
  expect(host.tools.forge.observations).toBe(reads);
  expect((await get()).status).toBe("waiting");
  const again = await delivery();
  expect(
    await rpc(page, "connector.set_delivery", {
      project: "default",
      expected: again.editor.revision,
      choice: { kind: "enable_project", connection: (await connection(page)).id },
    }),
  ).toMatchObject({ result: { ok: true } });
  await notify("all-checks-pass");
  await expect.poll(get, { timeout: 20_000 }).toMatchObject({
    status: "finished",
    decisions: [{ resolved_option: "green" }],
  });
  expect(host.tools.forge.observations).toBeGreaterThan(reads);

  // Only default has permission. A named run cannot borrow the default engine's grant.
  const unlinked = await rpc(page, "run.start", { project: "shop", workflow: "track" });
  expect(unlinked.result).toMatchObject({
    failures: [{ node: "publish", kind: "forge" }],
  });
  expect(unlinked.result.pull_request).toBeUndefined();
  // The notices-only process holds no repository token.
  expect(host.tools.githubScopes()).toEqual(["acme"]);

  expect(
    await rpc(page, "connector.set_delivery_provider", {
      owner: { kind: "personal" },
      expected: (await rpc(page, "connector.delivery_provider", { owner: { kind: "personal" } }))
        .result.revision,
      choice: { kind: "disable" },
    }),
  ).toMatchObject({ result: { ok: true } });
  Object.assign(host.tools.env, {
    GH_TOKEN: "unused-fixture",
    GITHUB_TOKEN: "unused-fixture",
    YUNTA_GITHUB_API_URL: host.tools.env.GITHUB_API_URL,
  });
  await host.restart();
  await expect
    .poll(async () => (await connection(page)).state, { timeout: 20_000 })
    .toBe("running");
  const disabled = await rpc(page, "run.start", { workflow: "track" });
  expect((await delivery()).source).toBe("disabled");
  expect(disabled.result).toMatchObject({
    failures: [{ node: "publish", kind: "forge" }],
  });
  expect(disabled.result.pull_request).toBeUndefined();
  expect(host.tools.forge.changes).toEqual(["publish", "check", "ready"]);
  expect(host.tools.deniedRoutes).toEqual([]);
});

test("Delivery applies to the owner and Projects asks for consent separately on each Git remote", async ({
  page,
  host,
}, info) => {
  test.setTimeout(90_000);
  const project = "default";
  const root = path.join(path.dirname(host.home), "shop");
  checkout(root, "https://github.com/acme/shop.git");
  checkout(host.mobile, "git@github.com:acme/tools.git");
  expect(
    (await rpc(page, "project.add", { name: "mobile", path: host.mobile })).error,
  ).toBeUndefined();
  // The host registers this project outside the browser session.
  await page.reload();
  host.tools.release("github");
  await page.getByRole("link", { name: "Pull request settings" }).click();
  await expect(page.getByRole("heading", { name: "Delivery", exact: true })).toBeVisible();
  await expect(page.getByRole("heading", { name: "Pull requests", exact: true })).toBeVisible();
  await expect(page.getByText("No provider selected", { exact: true })).toBeVisible();
  await capture(page, info.project.name, "delivery-empty");
  await openProject(page);
  const consent = page.getByRole("region", { name: "Pull requests", exact: true });
  await expect(consent.getByText("acme/shop", { exact: true })).toBeVisible();
  await capture(page, info.project.name, "project-no-account");
  await consent.getByRole("link", { name: "Connect an account" }).click();
  await expect(page.getByRole("heading", { name: "Connectors", exact: true })).toBeVisible();
  const name = "github";
  expect(await rpc(page, "connector.install", { name, revision: 0 })).toMatchObject({
    result: { ok: true },
  });
  const { revision } = await connector(page);
  expect(
    await rpc(page, "connector.authorize", { name, revision, credentials: host.tools.github }),
  ).toMatchObject({ result: { kind: "connected" } });
  const account = await connection(page);
  await page.getByRole("link", { name: "Pull request settings" }).click();
  const panel = page.getByRole("region", { name: "Pull requests", exact: true });
  await expect(panel.getByText("No provider selected")).toBeVisible();
  await chooseProvider(page);
  await openProject(page);
  await expect(consent.getByText(/GitHub/)).toBeVisible();
  await capture(page, info.project.name, "project-before-consent");
  await consent.getByRole("button", { name: "Enable pull requests" }).click();
  await page.getByRole("dialog").getByRole("button", { name: "Cancel" }).click();
  expect((await rpc(page, "connector.delivery", { project })).result.editor.project.granted).toBe(
    false,
  );
  await confirmDelivery(page, "acme/shop", info.project.name);
  expect((await connection(page)).policy.routes).toEqual({});
  const settings = page.getByRole("button", { name: "Settings", exact: true });
  if (await settings.isVisible()) await settings.click();
  await page
    .getByRole("navigation", { name: "Settings" })
    .getByRole("link", { name: "Delivery", exact: true })
    .click();
  await expect(panel.getByText("GitHub", { exact: true })).toBeVisible();
  await expect(panel.getByText("acme/shop", { exact: true })).toHaveCount(0);
  await expect(panel.getByText(account.account, { exact: true })).toHaveCount(0);
  await expect(page.getByRole("heading", { name: "Git and merge settings" })).toBeVisible();
  await expect(page.getByLabel("Pull request title", { exact: true })).toBeVisible();
  await expect(page.getByRole("textbox", { name: /repository|git remote/i })).toHaveCount(0);
  await expect(page.getByRole("button", { name: /^Switch project, / })).toHaveCount(0);
  await capture(page, info.project.name, "delivery-linked");
  await page.emulateMedia({ colorScheme: "dark" });
  await capture(page, info.project.name, "delivery-dark");
  await panel.getByRole("button", { name: "Change provider" }).click();
  await expect(page.getByRole("radio", { name: /^GitHub/ })).toBeChecked();
  await capture(page, info.project.name, "delivery-picker");
  await page.keyboard.press("Escape");
  await expect(panel.getByRole("button", { name: "Change provider" })).toBeFocused();
  await openProject(page, "mobile", "Manage project access");
  await expect(consent.getByText("acme/tools", { exact: true })).toBeVisible();
  await expect(consent.getByText("acme/shop", { exact: true })).toHaveCount(0);
  await expect(consent.getByRole("button", { name: "Disable pull requests" })).toHaveCount(0);
  await capture(page, info.project.name, "delivery-second-project");
  await confirmDelivery(page, "acme/tools");
  expect((await rpc(page, "connector.delivery", { project })).result.connection.kind).toBe(
    "connected",
  );
  await capture(page, info.project.name, "project-linked-dark");
});

async function linkOrganizationRepository(page: Page, host: ConnectorHost) {
  const name = "github";
  const organization = "acme";
  const project = "mobile";
  checkout(host.mobile, "git@github.com:Acme/Tools.git");
  host.tools.release(name);
  expect(
    (await rpc(page, "project.add", { name: project, path: host.mobile })).error,
  ).toBeUndefined();
  expect(
    (
      await rpc(page, "organization.save", {
        organization: { id: organization, name: "Acme", owners: ["nora"], projects: [project] },
      })
    ).error,
  ).toBeUndefined();
  expect(
    (
      await rpc(page, "workspace.save", {
        workspace: {
          id: "apps",
          name: "Apps",
          organization,
          projects: [project],
          members: [{ subject: "nora", project, access: "read" }],
        },
      })
    ).error,
  ).toBeUndefined();
  expect(await rpc(page, "connector.install", { name, revision: 0 })).toMatchObject({
    result: { ok: true },
  });
  const { revision } = await connector(page, name, organization);
  expect(
    await rpc(page, "connector.authorize", {
      name,
      revision,
      organization,
      credentials: host.tools.github,
    }),
  ).toMatchObject({ result: { kind: "connected" } });
  const account = (await connector(page, name, organization)).connections[0];
  if (!account) throw new Error("Missing organization connection");
  expect(
    await rpc(page, "connector.configure", {
      connection: account.id,
      revision: account.revision,
      routes: { "124": { kind: "projects", items: [{ project, workspace: "apps" }] } },
    }),
  ).toMatchObject({ result: { ok: true } });
  return { organization, project, account };
}

test("an automation chooses a linked repository and saves the exact provider fact", async ({
  page,
  host,
}, info) => {
  test.setTimeout(90_000);
  const { project } = await linkOrganizationRepository(page, host);
  await page.evaluate((activeProject) => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeProject, activeWorkspace: "apps" }),
    );
  }, project);
  await page.goto(new URL("/workspace?tab=automations", page.url()).href);
  await page.getByRole("button", { name: "Add automation" }).click();
  const dialog = page.getByRole("dialog", { name: "New automation" });
  await dialog.getByLabel("Automation ID").fill("tools");
  const source = dialog.getByRole("combobox", { name: "Where it comes from" });
  await source.selectOption("github");
  await dialog.getByLabel("Text", { exact: true }).fill("*");
  await dialog.getByRole("combobox", { name: "Project" }).selectOption(project);
  await dialog.getByRole("button", { name: "Add Repository", exact: true }).click();
  const field = dialog.getByRole("combobox", { name: "Repository", exact: true });
  await expect(field).toHaveAttribute("placeholder", "Search or type");
  await field.click();
  const suggestions = page.getByRole("listbox", { name: "Suggestions for Repository" });
  await expect(suggestions.getByRole("option")).toHaveCount(1);
  await expect(suggestions.getByText("acme/tools", { exact: true })).toBeVisible();
  await expect(dialog.getByRole("alert")).toHaveCount(0);
  await expect(dialog.getByRole("button", { name: "Create automation" })).toBeDisabled();
  await capture(page, info.project.name, "repository-rule");
  await field.press("Escape");
  await expect(suggestions).toHaveCount(0);
  await expect(dialog).toBeVisible();
  await field.fill("TOOLS");
  if (info.project.name === "chromium-mobile") {
    await suggestions.getByRole("option", { name: "acme/tools" }).click();
  } else {
    await field.press("ArrowDown");
    await field.press("Enter");
  }
  await expect(field).toHaveValue("acme/tools");
  await expect(dialog).toBeVisible();
  await capture(page, info.project.name, "repository-chosen");
  await dialog.getByRole("button", { name: "Create automation" }).click();
  await expect(dialog).toHaveCount(0);
  const saved = await rpc(page, "workspace.list", {});
  expect(saved.result?.items.find((w) => w.id === "apps")?.automations).toMatchObject([
    { id: "tools", source: "github", project, conditions: { facts: { repository: "acme/tools" } } },
  ]);
});

test("Delivery keeps each organization separate from personal defaults", async ({
  page,
  host,
}, info) => {
  test.skip(info.project.name !== "chromium-desktop", "Exercise the organization boundary once.");
  test.setTimeout(90_000);
  const { organization, project, account } = await linkOrganizationRepository(page, host);
  await page.goto(new URL("/settings/delivery?owner=personal", page.url()).href);
  const panel = page.getByRole("region", { name: "Pull requests", exact: true });
  await expect(panel.getByText("No provider selected")).toBeVisible();
  await expect(panel.getByRole("link", { name: "Connect an account" })).toBeVisible();
  await capture(page, info.project.name, "delivery-personal");
  await page
    .getByRole("combobox", { name: "Settings owner" })
    .selectOption(`organization:${organization}`);
  await expect(page.getByText(/All projects in Acme/)).toBeVisible();
  await expect(panel.getByText(account.account, { exact: true })).toHaveCount(0);
  await expect(page.getByLabel("Settings for", { exact: true })).toHaveCount(0);
  await chooseProvider(page);
  await capture(page, info.project.name, "delivery-organization");
  await openProject(page, project);
  await confirmDelivery(page, "Acme/Tools");
  const incoming = await incomingRequests(page);
  await expect(incoming.getByText(account.account, { exact: true })).toBeVisible();
  await incoming.getByRole("link", { name: "Manage accounts" }).click();
  await expect(page).toHaveURL(/\/settings\/connectors\?organization=acme$/);
  await expect(page.getByRole("combobox", { name: "Organization", exact: true })).toHaveValue(
    organization,
  );
  await page.getByRole("link", { name: "Pull request settings" }).click();
  await expect(panel.getByText("GitHub", { exact: true })).toBeVisible();
  await expect(page.getByRole("combobox", { name: "Settings owner" })).toHaveValue(
    `organization:${organization}`,
  );
  expect(
    (await rpc(page, "connector.delivery_provider", { owner: { kind: "personal" } })).result.source,
  ).toBe("unset");
});

test("a checked release receives signed requests, survives a restart and leaves linked accounts on removal", async ({
  page,
  host,
}, info) => {
  test.skip(info.project.name !== "chromium-desktop", "Run the process lifecycle once.");
  test.setTimeout(120_000);
  const name = "github";
  const credentials = host.tools.github;
  const root = path.join(host.home, ".yunta/data/connectors/github");
  const install = (name: string) => rpc(page, "connector.install", { name, revision: 0 });
  host.tools.release(name);
  expect((await install("unknown")).error).toBeDefined();
  expect((await install("/tmp/program")).error).toBeDefined();
  host.tools.corrupt(true);
  expect((await install(name)).error.data.rule).toBe("connector_download");
  expect((await connector(page)).state).toBe("available");
  host.tools.corrupt(false);
  expect(await install(name)).toMatchObject({ result: { ok: true } });
  const installed = await connector(page);
  expect(installed.state).toBe("installed");
  const revision = installed.revision;
  const invalid = await rpc(page, "connector.authorize", {
    name,
    revision,
    credentials: { ...credentials, GITHUB_PRIVATE_KEY: "invalid-private-key" },
  });
  expect(invalid.error.data.rule).toBe("connector_authorization");
  expect(JSON.stringify(invalid)).not.toContain("invalid-private-key");
  expect((await connector(page)).connections).toEqual([]);
  expect(host.tools.store.count()).toBe(0);
  const authorized = await rpc(page, "connector.authorize", { name, revision, credentials });
  expect(authorized.result).toMatchObject({ kind: "connected" });
  const account = await connection(page);
  expect(account).toMatchObject({
    id: authorized.result.connection,
    authentication: "installation",
    state: "paused",
    permissions: { manage: true, edit_routes: true, rotate: true, delegate: true, approve: false },
  });
  expect(account.policy.sources.map((s) => s.id)).toEqual(["123", "124"]);
  expect(host.tools.githubScopes()).toEqual(["acme"]);
  const routes = { "123": { kind: "projects", items: [{ project: "default" }] } } satisfies Record<
    string,
    ConnectorScope
  >;
  const save = (revision: number, routes: Record<string, ConnectorScope>) =>
    rpc(page, "connector.configure", { connection: account.id, revision, routes });
  const saves = await Promise.all([save(account.revision, routes), save(account.revision, routes)]);
  expect(saves.filter((result) => result.result?.ok)).toHaveLength(1);
  expect(saves.find((result) => result.error)?.error.data.rule).toBe("connector_revision");
  const running = await connector(page);
  expect(running.can_remove).toBe(false);
  expect((await rpc(page, "connector.remove", { name, revision })).error.data.rule).toBe(
    "connector_settings",
  );
  const settings = await connection(page);
  expect(settings.state).toBe("running");
  expect(host.tools.githubScopes()).toEqual(["acme", "acme/shop"]);
  const listener = settings.listeners[0];
  if (!listener) throw new Error("No listener");
  const { port } = listener;
  expect(listener.received).toBe(false);
  expect(fs.statSync(path.join(root, "settings.json")).mode & 0o077).toBe(0);
  expect(host.tools.store.count()).toBe(1);
  const sealed = path.join(host.home, ".yunta/data/connector-secrets");
  const [envelope] = fs.readdirSync(sealed);
  if (!envelope) throw new Error("Missing encrypted connector credentials");
  expect(fs.statSync(path.join(sealed, envelope)).mode & 0o077).toBe(0);
  for (const value of [
    credentials.GITHUB_PRIVATE_KEY.slice(40, 85),
    credentials.YUNTA_GITHUB_WEBHOOK_SECRET,
    "fixture-installation-token-",
  ])
    expect(JSON.stringify(running)).not.toContain(value);
  const source = { installation: { id: 73 }, repository: { id: 123, full_name: "acme/shop" } };
  expect((await githubEvent(port, "ping", source, "invalid", "invalid")).status).toBe(401);
  expect(
    (await githubEvent(port, "ping", { ...source, installation: { id: 74 } }, "other-installation"))
      .status,
  ).toBe(403);
  expect(
    (
      await githubEvent(
        port,
        "ping",
        { ...source, repository: { ...source.repository, id: 124 } },
        "other-repo",
      )
    ).status,
  ).toBe(403);
  expect((await connection(page)).listeners[0]?.received).toBe(false);
  const endpoint = running.description.endpoints[0]?.path;
  if (!listener.callback || !endpoint) throw new Error("Missing shared webhook address");
  const url = new URL(listener.callback + endpoint, page.url());
  expect((await githubEvent({ url, forwarded: false }, "ping", source, "insecure")).status).toBe(
    404,
  );
  const proxy = { url, forwarded: true };
  expect((await githubEvent(proxy, "ping", source, "bad-signature", "invalid")).status).toBe(401);
  expect((await connection(page)).listeners[0]?.received).toBe(false);
  expect((await githubEvent(proxy, "ping", source, "valid")).status).toBe(200);
  expect((await connection(page)).listeners[0]?.received).toBe(true);
  const link = { bridge: account.id, account: "alice", subject: "alice" };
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
  const item = { ...source, sender, issue };
  await githubEvent(port, "issues", { ...item, action: "opened" }, "opening");
  expect((await rpc(page, "run.list", {})).result.items).toEqual([]);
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
  expect((await rpc(page, "run.list", {})).result.items).toHaveLength(1);
  host.tools.store.lock(true);
  await host.restart();
  expect((await connection(page)).state).toBe("locked");
  await expect(fetch(`http://127.0.0.1:${port}/healthz`)).rejects.toThrow();
  host.tools.store.lock(false);
  await host.restart();
  await expect
    .poll(async () => (await connection(page)).state, { timeout: 20_000 })
    .toBe("running");
  expect((await connection(page)).listeners[0]).toMatchObject({ port, received: true });
  const replace = (credentials: Record<string, string>) =>
    rpc(page, "connector.authorize", {
      name,
      connection: account.id,
      revision: settings.revision,
      credentials,
    });
  expect((await replace({ GITHUB_PRIVATE_KEY: "wrong" })).error.data.rule).toBe(
    "connector_authorization",
  );
  const wrongAccount = await replace({ GITHUB_INSTALLATION_ID: "74" });
  expect(wrongAccount.error.data.rule).toBe("connector_settings");
  expect(host.tools.revokedAccounts).toEqual(["north"]);
  expect(host.tools.githubScopes()).toEqual(["acme", "acme/shop"]);
  expect((await connection(page)).state).toBe("running");
  const secret = "sample-replacement";
  expect((await replace({ YUNTA_GITHUB_WEBHOOK_SECRET: secret })).result).toMatchObject({
    kind: "connected",
    connection: account.id,
  });
  const rotated = await connection(page);
  expect(rotated.listeners[0]).toMatchObject({
    port,
    received: false,
    callback: listener.callback,
  });
  expect(rotated.policy.routes).toEqual(routes);
  expect(host.tools.store.count()).toBe(1);
  expect(fs.existsSync(path.join(sealed, envelope))).toBe(false);
  expect((await githubEvent(port, "ping", source, "old-secret")).status).toBe(401);
  expect((await connection(page)).listeners[0]?.received).toBe(false);
  expect((await githubEvent(port, "ping", source, "new-secret", secret)).status).toBe(200);
  expect((await connection(page)).listeners[0]?.received).toBe(true);
  expect((await save(rotated.revision, {})).result.ok).toBe(true);
  const paused = await connection(page);
  expect(paused.state).toBe("paused");
  expect(paused.listeners).toEqual([]);
  expect(host.tools.githubScopes()).toEqual(["acme"]);
  await expect(fetch(`http://127.0.0.1:${port}/healthz`)).rejects.toThrow();
  expect((await save(paused.revision, routes)).result.ok).toBe(true);
  const resumed = await connection(page);
  expect(resumed.state).toBe("running");
  expect(resumed.listeners[0]?.received).toBe(false);
  const livePort = resumed.listeners[0]?.port;
  if (!livePort) throw new Error("Missing resumed listener");
  expect(
    (
      await rpc(page, "connector.control", {
        connection: account.id,
        revision: resumed.revision,
        action: "revoke",
      })
    ).result.ok,
  ).toBe(true);
  expect(host.tools.revokedAccounts).toEqual(["north", "acme", "acme"]);
  expect(host.tools.githubScopes()).toEqual([]);
  expect(host.tools.store.count()).toBe(0);
  expect(fs.readdirSync(sealed)).toEqual([]);
  const revoked = await connector(page);
  expect(revoked).toMatchObject({ state: "installed", can_remove: true, connections: [] });
  expect(
    (await rpc(page, "connector.remove", { name, revision: revoked.revision })).result.ok,
  ).toBe(true);
  expect((await connector(page)).state).toBe("available");
  expect((await rpc(page, "identity.list", { bridge: account.id })).result.items).toContainEqual(
    link,
  );
  expect((await rpc(page, "run.list", {})).result.items).toHaveLength(1);
  expect(fs.existsSync(path.join(root, "bridges"))).toBe(false);
  expect(fs.readFileSync(path.join(root, "settings.json"), "utf8")).not.toContain("sample-");
  await expect(fetch(`http://127.0.0.1:${livePort}/healthz`)).rejects.toThrow();
});

test("authorize an account, link sources from two projects, reopen and uninstall", async ({
  page,
  host,
}, info) => {
  test.setTimeout(90_000);
  host.tools.release("github");
  checkout(path.join(path.dirname(host.home), "shop"), "https://github.com/acme/shop.git");
  checkout(host.mobile, "git@github.com:acme/tools.git");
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
  await expect(button("Connect with GitHub")).toBeVisible({
    timeout: 20_000,
  });
  await capture(page, info.project.name, "setup");
  await button("Connectors").click();
  await button("Set up GitHub").click();
  const github = host.tools.github;
  await page.getByLabel("App ID", { exact: true }).fill(github.GITHUB_APP_ID);
  const privateKey = page.getByLabel("Private key", { exact: true });
  await privateKey.setInputFiles({
    name: "app.pem",
    mimeType: "application/x-pem-file",
    buffer: Buffer.from(github.GITHUB_PRIVATE_KEY),
  });
  const webhook = page.getByLabel("Webhook secret", { exact: true });
  await webhook.fill(github.YUNTA_GITHUB_WEBHOOK_SECRET);
  await page.getByLabel("Installation ID", { exact: true }).fill(github.GITHUB_INSTALLATION_ID);
  await button("Connect with GitHub").click();
  await expect(page.getByText("GitHub connected.", { exact: true })).toBeVisible({
    timeout: 20_000,
  });
  await expect(button("Uninstall GitHub")).toHaveCount(0);
  await button("Change credentials").click();
  await expect(privateKey).toHaveValue("");
  await expect(webhook).toHaveValue("");
  await button("Cancel").click();
  await expect(page.getByRole("heading", { name: "acme/tools" })).toBeVisible();
  await expect(button("Link repositories")).toHaveCount(0);
  await expect(button("Link acme/shop")).toHaveCount(0);
  await expect(page.getByRole("main").getByText("Connected", { exact: true })).toBeVisible();
  await expect(page.getByText("0 of 2 repositories linked", { exact: true })).toBeVisible();
  await capture(page, info.project.name, "available-repositories");
  await openProject(page);
  const projectLinks = await incomingRequests(page);
  const choose = (name: string) =>
    page.getByRole("dialog").getByRole("checkbox", { name, exact: true }).check();
  const first = page.getByRole("dialog").getByRole("checkbox").first();
  await button("Link repositories").click();
  await expect(first).toHaveAccessibleName("acme/shop");
  await expect(first).toHaveAccessibleDescription("Git remote");
  await expect(first).not.toBeChecked();
  await choose("acme/shop");
  await capture(page, info.project.name, "projects");
  await button("Save links").click();
  await expect(projectLinks.getByText("Links saved.", { exact: true })).toBeVisible({
    timeout: 20_000,
  });
  await expect(projectLinks.getByText("acme/shop", { exact: true })).toBeVisible();
  await openProject(page, "mobile", "Projects");
  await incomingRequests(page);
  await button("Link repositories").click();
  await expect(first).toHaveAccessibleName("acme/tools");
  await expect(first).toHaveAccessibleDescription("Git remote");
  await expect(first).not.toBeChecked();
  await expect(page.getByRole("checkbox", { name: "acme/shop" })).not.toBeChecked();
  await choose("acme/shop");
  await choose("acme/tools");
  await capture(page, info.project.name, "multiple-repositories");
  await button("Save links").click();
  await expect(projectLinks.getByText("Links saved.", { exact: true })).toBeVisible({
    timeout: 20_000,
  });
  await page.reload();
  await incomingRequests(page);
  await expect(projectLinks.getByText("acme/shop · acme/tools", { exact: true })).toBeVisible();
  await capture(page, info.project.name, "project-multiple");
  await projectLinks.getByRole("link", { name: "Manage accounts" }).click();
  await button("Configure GitHub").click();
  await expect(
    page.getByRole("list", { name: "Repositories" }).getByRole("heading", { name: "acme/tools" }),
  ).toBeVisible();
  await capture(page, info.project.name, "linked");
  const settings = await connection(page);
  expect(settings.policy.routes).toEqual({
    "123": { kind: "projects", items: [{ project: "default" }, { project: "mobile" }] },
    "124": { kind: "projects", items: [{ project: "mobile" }] },
  });
  expect(settings.listeners).toHaveLength(2);
  const acme = ["acme", "acme/shop", "acme/tools"];
  expect(host.tools.githubScopes()).toEqual(acme);
  const callback = settings.listeners[0]?.callback;
  expect(callback).toMatch(/^\/hooks\/github\//);
  expect(settings.listeners.every((listener) => listener.callback === callback)).toBe(true);
  await button("Link account").click();
  const linkDialog = page.getByRole("dialog", { name: "Link account" });
  await expect(linkDialog.getByText(/GitHub · acme/)).toBeVisible();
  await expect(linkDialog.getByRole("combobox")).toHaveCount(0);
  await linkDialog.getByLabel("GitHub login", { exact: true }).fill("alice");
  await linkDialog.getByLabel("Person", { exact: true }).fill("alice");
  await linkDialog.getByRole("button", { name: "Link account" }).click();
  await expect(page.getByText("Account linked.", { exact: true })).toBeVisible();
  const link = { bridge: settings.id, account: "alice", subject: "alice" };
  expect(await rpc(page, "identity.list", { bridge: settings.id })).toMatchObject({
    result: { items: [link] },
  });
  for (const [id, full_name] of [
    [123, "acme/shop"],
    [124, "acme/tools"],
  ] as const) {
    const listener = settings.listeners.find((item) => item.source === String(id));
    if (!listener) throw new Error(`No listener for ${full_name}`);
    const payload = {
      installation: { id: 73 },
      repository: { id, full_name },
      action: "created",
      issue: { number: 41 },
      comment: { id, user: { login: "alice" }, body: "/yunta status" },
    };
    const response = await githubEvent(listener.port, "issue_comment", payload, `status-${id}`);
    expect(response.status).toBe(200);
    await expect.poll(() => host.tools.commentRepositories).toContain(full_name);
  }
  expect(host.tools.commentRepositories).toEqual(["acme/shop", "acme/tools"]);
  expect((await rpc(page, "run.list", {})).result.items).toEqual([]);
  await button("Connection access").click();
  await page.getByLabel("Who can start runs").selectOption("none");
  await page.getByLabel("Edit links", { exact: true }).fill("alice");
  await page.getByLabel("Replace credentials", { exact: true }).fill("group:ops");
  await capture(page, info.project.name, "access");
  await button("Save access").click();
  await expect(page.getByText("Connection access saved.", { exact: true })).toBeVisible({
    timeout: 20_000,
  });
  expect((await connection(page)).access).toEqual({
    users: [],
    editors: ["alice"],
    rotators: ["group:ops"],
    managers: [],
    approvers: [],
  });
  await button("Connect another").click();
  await expect(page.getByLabel("App registration")).toHaveValue(settings.id);
  await expect(privateKey).toHaveCount(0);
  await page.getByLabel("Installation ID", { exact: true }).fill("74");
  await button("Connect with GitHub").click();
  const selected = page.getByRole("combobox", { name: "Connection", exact: true });
  const second = "north (yunta-sandbox[bot])";
  await expect(page.getByRole("heading", { name: second, exact: true })).toBeVisible({
    timeout: 20_000,
  });
  await openProject(page);
  await incomingRequests(page);
  const other = projectLinks.getByRole("listitem").filter({ hasText: second });
  await other.getByRole("button", { name: "Link repositories" }).click();
  await choose("north/site");
  await expect(page.getByRole("checkbox", { name: "acme/shop" })).toHaveCount(0);
  await button("Save links").click();
  await expect(projectLinks.getByText("Links saved.", { exact: true })).toBeVisible({
    timeout: 20_000,
  });
  await projectLinks.getByRole("link", { name: "Manage accounts" }).click();
  await button("Configure GitHub").click();
  const accounts = (await connector(page)).connections;
  expect(accounts).toHaveLength(2);
  const north = accounts.find((item) => item.account === second);
  if (!north) throw new Error("Missing second GitHub installation");
  await selected.selectOption(north.id);
  await expect(selected).toHaveValue(north.id);
  expect(north.listeners).toMatchObject([{ callback, running: true, source: "125" }]);
  expect(host.tools.githubScopes()).toEqual([...acme, "north", "north/site"]);
  await button("Suspend").click();
  await expect(button("Resume")).toBeVisible();
  const suspended = (await connector(page)).connections;
  expect(suspended.find((item) => item.id === north.id)?.state).toBe("suspended");
  expect(suspended.find((item) => item.id === settings.id)?.state).toBe("running");
  expect(host.tools.githubScopes()).toEqual([...acme, "north"]);
  expect(host.tools.revokedAccounts).toEqual([]);
  await button("Resume").click();
  await expect(page.getByText("Connection resumed.", { exact: true })).toBeVisible({
    timeout: 20_000,
  });
  expect(host.tools.githubScopes()).toEqual([...acme, "north", "north/site"]);
  await selected.selectOption(settings.id);
  await expect(page.getByRole("heading", { name: settings.account, exact: true })).toBeVisible();
  await selected.selectOption(north.id);
  await revoke(page);
  expect(host.tools.githubScopes()).toEqual(acme);
  expect((await connection(page)).policy.routes).toEqual(settings.policy.routes);
  await expect(button("Uninstall GitHub")).toHaveCount(0);
  await revoke(page);
  expect(host.tools.githubScopes()).toEqual([]);
  expect(host.tools.revokedAccounts).toEqual(["north", "acme"]);
  expect(host.tools.store.count()).toBe(0);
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

test("a signed policy survives restart, restricts installation and blocks self-approval", async ({
  page,
  host,
}, info) => {
  test.skip(
    !["chromium-desktop", "chromium-mobile"].includes(info.project.name),
    "Check policy controls on desktop and mobile.",
  );
  test.setTimeout(90_000);
  await page.goto(new URL("/settings/policy", page.url()).href);
  await page.getByText("Connector policy", { exact: true }).click();
  const save = page.getByRole("button", { name: /Save signed policy/ });
  await page.getByRole("switch", { name: "Require approval from another person" }).click();
  await page.getByRole("switch", { name: "Require specific projects or teams" }).click();
  const days = page.getByLabel("Reconnect after (days)");
  await days.fill("0");
  await expect(days).toHaveAttribute("aria-invalid", "true");
  await expect(save).toBeDisabled();
  await days.fill("30");
  for (const [name, choice] of [
    ["Allowed connectors", "GitHub"],
    ["Allowed credential stores", "Linux Secret Service"],
  ] as const) {
    const group = page.getByRole("group", { name });
    await group.getByRole("radio", { name: "Selected" }).check();
    await expect(group.getByRole("alert")).toBeVisible();
    await expect(save).toBeDisabled();
    await group.getByRole("checkbox", { name: choice }).check();
    await expect(save).toBeEnabled();
  }
  await capture(page, info.project.name, "policy");
  await save.click();
  await expect(page.getByText(/Connections outside its limits pause/)).toBeVisible();
  await page.getByRole("button", { name: "Sign & apply policy" }).click();
  await expect(page.getByText("Signed server policy activated.")).toBeVisible();
  await host.restart();
  expect((await rpc(page, "policy.status", {})).result).toMatchObject({
    active: true,
    policy: {
      connectors: {
        require_approval: true,
        forbid_all_projects: true,
        max_credential_age_days: 30,
        providers_allow: ["github"],
        stores_allow: ["secret_service"],
      },
    },
  });
  expect((await rpc(page, "connector.list", {})).result).toMatchObject({
    requires_approval: true,
    allows_all: false,
    store: "Linux Secret Service",
  });
  expect((await connector(page, "slack")).allowed).toBe(false);
  expect((await connector(page)).allowed).toBe(true);
  const denied = await rpc(page, "connector.install", { name: "slack", revision: 0 });
  expect(denied.error.data.rule).toBe("connector_owner");
  host.tools.release("github");
  await page.getByRole("button", { name: "Install GitHub" }).click();
  await expect(page.getByText(/An approver must review this connection/)).toBeVisible({
    timeout: 20_000,
  });
  const installed = await connector(page);
  const authorized = await rpc(page, "connector.authorize", {
    name: "github",
    revision: installed.revision,
    credentials: host.tools.github,
  });
  expect(authorized.result).toMatchObject({ kind: "connected" });
  const account = await connection(page);
  const proposed = await rpc(page, "connector.configure", {
    connection: account.id,
    revision: account.revision,
    routes: { "123": { kind: "projects", items: [{ project: "default" }] } },
  });
  expect(proposed.result).toMatchObject({ ok: true });
  await page.reload();
  await page.getByRole("button", { name: "Configure GitHub" }).click();
  await expect(page.getByText("Awaiting approval", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Approve", exact: true })).toHaveCount(0);
  const pending = await connection(page);
  expect(pending).toMatchObject({
    state: "awaiting_approval",
    permissions: { approve: false },
    listeners: [{ source: "123", running: false }],
  });
  const approval = await rpc(page, "connector.control", {
    connection: pending.id,
    revision: pending.revision,
    action: "approve",
  });
  expect(approval.error.data.rule).toBe("connector_owner");
  expect(await connection(page)).toEqual(pending);
  expect(host.tools.githubScopes()).toEqual(["acme"]);
  await capture(page, info.project.name, "approval");
  await revoke(page);
  expect(host.tools.githubScopes()).toEqual([]);
  expect(host.tools.store.count()).toBe(0);
});

async function slackConsent(page: Page) {
  await expect(page.getByText(consentRedirect, { exact: true })).toBeVisible();
  await page.getByLabel("Client ID", { exact: true }).fill(slack.SLACK_CLIENT_ID);
  await page.getByLabel("Client secret", { exact: true }).fill(slack.SLACK_CLIENT_SECRET);
  await page.getByLabel("Signing secret", { exact: true }).fill(slack.YUNTA_SLACK_SIGNING_SECRET);
  await page.getByRole("button", { name: "Add to Slack" }).click();
  const link = page.getByRole("link", { name: "Open Slack" });
  await expect(link).toHaveAttribute("target", "_blank");
  await expect(link).toHaveAttribute("rel", "noopener noreferrer");
  const href = await link.getAttribute("href");
  if (!href) throw new Error("Missing Slack consent link");
  const url = new URL(href);
  expect(url.origin + url.pathname).toBe("https://slack.com/oauth/v2/authorize");
  const state = url.searchParams.get("state");
  if (!state) throw new Error("Missing OAuth state");
  expect(Object.fromEntries(url.searchParams)).toEqual({
    client_id: slack.SLACK_CLIENT_ID,
    redirect_uri: consentRedirect,
    scope: slackScope,
    state,
  });
  const exposed = await rpc(page, "connector.complete", { pending_id: state });
  expect(exposed.error.data.rule).toBe("connector_settings");
  const callback = new URL(new URL(consentRedirect).pathname, page.url());
  callback.search = new URLSearchParams({ state, code: "fixture-consent-code" }).toString();
  return callback;
}

test("channel scopes limit a signed Slack request and only confirmation starts the reviewed projects", async ({
  page,
  host,
}, info) => {
  test.setTimeout(120_000);
  host.tools.release("slack");
  expect(
    (await rpc(page, "project.add", { name: "mobile", path: host.mobile })).error,
  ).toBeUndefined();
  const large = info.project.name === "chromium-desktop";
  const apps = Array.from(
    { length: large ? 118 : 0 },
    (_, i) => `app-${String(i + 1).padStart(3, "0")}`,
  );
  for (const name of apps) {
    const repo = path.join(path.dirname(host.mobile), name);
    fs.cpSync(host.mobile, repo, { recursive: true });
    expect((await rpc(page, "project.add", { name, path: repo })).error).toBeUndefined();
  }
  await page.reload();
  const button = (name: string) => page.getByRole("button", { name, exact: true });
  const dialog = page.getByRole("dialog");
  const choose = async (name: string) => {
    await dialog.getByRole("searchbox").fill(name);
    await dialog.getByRole("checkbox", { name, exact: true }).check();
  };
  await button("Install Slack").click();
  await expect(button("Add to Slack")).toBeVisible({ timeout: 20_000 });
  expect((await rpc(page, "connector.list", {})).result.consent_redirect).toBe(consentRedirect);
  const abandoned = await slackConsent(page);
  await button("Cancel").click();
  await expect(page.getByText("Slack authorization cancelled.")).toBeVisible();
  await expect(page.getByLabel("Client secret", { exact: true })).toHaveValue("");
  expect((await fetch(abandoned)).status).toBe(400);
  expect(host.tools.slackGrants()).toBe(0);
  const callback = await slackConsent(page);
  await capture(page, info.project.name, "consent");
  const accepted = await fetch(callback);
  expect(accepted.status).toBe(200);
  expect(accepted.headers.get("cache-control")).toBe("no-store");
  expect(accepted.headers.get("referrer-policy")).toBe("no-referrer");
  expect((await fetch(callback)).status).toBe(400);
  await expect(page.getByText("Slack connected.", { exact: true })).toBeVisible({
    timeout: 20_000,
  });
  await expect
    .poll(
      async () => {
        const current = await connection(page, "slack");
        return (current.expires_at_ms ?? 0) - current.authorized_at_ms;
      },
      { timeout: 20_000 },
    )
    .toBeGreaterThan(3_600_000);
  expect(host.tools.slackGrants()).toBe(2);
  await expect.poll(host.tools.activeBotTokens).toBe(1);
  await expect.poll(host.tools.store.count).toBe(1);
  await host.restart();
  await button("Configure Slack").click();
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
  await expect(page.getByText("Links saved.", { exact: true })).toBeVisible({ timeout: 20_000 });
  await expect(page.getByRole("heading", { name: "Acme (yunta)", exact: true })).toBeVisible();
  await capture(page, info.project.name, "channels");
  const settings = await connection(page, "slack");
  expect(settings).toMatchObject({ state: "running", authentication: "authorization_code" });
  expect(settings.policy.routes).toEqual({
    "T01/C01": { kind: "projects", items: [{ project: "mobile" }] },
    "T01/C02": { kind: "all" },
  });
  expect(settings.listeners).toHaveLength(1);
  const port = settings.listeners[0]?.port;
  if (!port) throw new Error("Missing shared listener");
  const link = { bridge: settings.id, account: "T01/U02", subject: "alice" };
  expect(await rpc(page, "identity.link", link)).toMatchObject({ result: link });
  const interact = (payload: Record<string, unknown>) =>
    slackRequest(port, {
      payload: JSON.stringify({
        api_app_id: "A01",
        team: { id: "T01" },
        user: { id: "U02", team_id: "T01" },
        ...payload,
      }),
    });
  const request = async (channel: string) => {
    const count = host.tools.modals.length;
    const offer = await slackRequest(port, {
      api_app_id: "A01",
      team_id: "T01",
      channel_id: channel,
      user_id: "U02",
      command: "/yunta",
      trigger_id: `ask-${channel}-${count}`,
      text: "run fix check the cart",
    });
    expect(offer.response_type).toBe("ephemeral");
    const action = offer.blocks.find((b: { elements?: unknown }) => b.elements)?.elements[0];
    expect(action, offer.text).toMatchObject({ type: "button" });
    await interact({
      type: "block_actions",
      channel: { id: channel },
      trigger_id: `open-${channel}-${count}`,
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
    const search = async (value: string) =>
      (
        await interact({
          type: "block_suggestion",
          view,
          block_id,
          action_id,
          value,
        })
      ).options;
    const review = async (options: unknown[]) => {
      const values = {
        [block_id]: { [action_id]: { type: "multi_external_select", selected_options: options } },
      };
      const response = await interact({
        type: "view_submission",
        view: { ...view, state: { values } },
      });
      expect(response.response_action).toBe("push");
      return { ...response.view, id: `VREVIEW${id}`, root_view_id: id, previous_view_id: id };
    };
    return { search, review };
  };
  const runs = async () => (await rpc(page, "run.list", { all: true })).result.items;
  const support = await request("C01");
  expect(await support.search("")).toMatchObject([{ text: { text: "mobile" } }]);
  if (large) {
    const all = await request("C02");
    expect(await all.search("")).toHaveLength(100);
    const choices = [];
    for (const query of ["app-0", "app-1", "default", "mobile"])
      choices.push(...(await all.search(query)));
    expect(choices).toHaveLength(120);
    const reviewed = await all.review(choices);
    expect(reviewed.submit.text).toBe("Confirm 120 runs");
    const summary = JSON.stringify(reviewed.blocks);
    for (const name of [...apps, "default", "mobile"]) expect(summary).toContain(name);
    expect(await runs()).toEqual([]);
    const { bridge, account } = link;
    expect((await rpc(page, "identity.unlink", { bridge, account })).error).toBeUndefined();
    const denied = await interact({ type: "view_submission", view: reviewed });
    expect(denied.response_action).toBe("update");
    expect(await runs()).toEqual([]);
    expect(await rpc(page, "identity.link", link)).toMatchObject({ result: link });
  }
  const company = await request("C02");
  const pair = [...(await company.search("default")), ...(await company.search("mobile"))];
  expect(pair).toMatchObject([{ text: { text: "default" } }, { text: { text: "mobile" } }]);
  const view = await company.review(pair);
  for (const project of ["mobile", "default"])
    expect(JSON.stringify(view.blocks)).toContain(project);
  expect(await runs()).toEqual([]);
  const confirm = { type: "view_submission", view };
  expect((await interact(confirm)).response_action).toBe("clear");
  await interact(confirm);
  await expect.poll(async () => (await runs()).length, { timeout: 15_000 }).toBe(2);
  expect((await connection(page, "slack")).listeners[0]?.received).toBe(true);
  await expect(page.getByText("Webhook verified", { exact: true })).toBeVisible({
    timeout: 15_000,
  });
  await revoke(page);
  expect(host.tools.revokedAccounts).toEqual(["T01"]);
  expect(host.tools.activeBotTokens()).toBe(0);
  expect(host.tools.store.count()).toBe(0);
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
    "Jira Cloud site": jira.YUNTA_JIRA_URL,
    "Cloud ID": jira.JIRA_CLOUD_ID,
    "Client ID": jira.JIRA_CLIENT_ID,
    "Client secret": jira.JIRA_CLIENT_SECRET,
    "Webhook secret": jira.YUNTA_JIRA_WEBHOOK_SECRET,
  }))
    await page.getByLabel(label, { exact: true }).fill(value);
  await button("Connect with Atlassian").click();
  await expect(page.getByText("Jira connected.", { exact: true })).toBeVisible({ timeout: 20_000 });
  await openProject(page);
  await (await incomingRequests(page))
    .getByRole("button", { name: "Link Jira projects", exact: true })
    .click();
  await page.getByRole("checkbox", { name: "Website (WEB)", exact: true }).check();
  await button("Save links").click();
  await expect(page.getByText("Links saved.", { exact: true })).toBeVisible({ timeout: 20_000 });
  await page.getByRole("link", { name: "Manage accounts" }).click();
  await button("Configure Jira").click();
  const settings = await connection(page, "jira");
  expect(settings).toMatchObject({
    account: "acme.atlassian.net (Yunta Bot)",
    state: "running",
    authentication: "service_account",
  });
  expect(settings.policy.routes).toEqual({
    "acme.atlassian.net/WEB": { kind: "projects", items: [{ project: "default" }] },
  });
  await capture(page, info.project.name, "jira");
  const target = { connection: settings.id, revision: settings.revision };
  const unknown = await rpc(page, "connector.configure", {
    ...target,
    routes: { "acme.atlassian.net/OTHER": { kind: "projects", items: [{ project: "default" }] } },
  });
  expect(unknown.error.data.rule).toBe("connector_settings");
  for (const [url, rule] of [
    ["https://other.atlassian.net", "connector_identity"],
    ["https://example.org", "connector_authorization"],
  ] as const) {
    const answer = await rpc(page, "connector.authorize", {
      name: "jira",
      ...target,
      credentials: { YUNTA_JIRA_URL: url },
    });
    expect(answer.error.data.rule).toBe(rule);
  }
  expect(await connection(page, "jira")).toEqual(settings);
  await revoke(page);
  expect((await connector(page, "jira")).connections).toEqual([]);
  expect(host.tools.store.count()).toBe(0);
});

test("the host admits a reviewed external package without a new web build", async ({
  page,
  host,
}, info) => {
  test.setTimeout(90_000);
  const name = "beacon";
  const label = "Published by Example Labs";
  const button = (name: string) => page.getByRole("button", { name, exact: true });
  await expect(button("Install Beacon")).toHaveCount(0);
  const base = path.dirname(host.home);
  const dir = path.join(base, "Approved tools");
  const config = path.join(base, "catalog.json");
  const binary = path.join(dir, "yunta-bridge-beacon");
  fs.cpSync(path.resolve("../examples/connectors/beacon"), dir, { recursive: true });
  const prepare = (publisher: string) =>
    fs.writeFileSync(
      config,
      execFileSync(YUNTA_BIN, ["bridge", "catalog", "--publisher", publisher, dir]),
      { mode: 0o600 },
    );
  prepare("Example Labs");
  Object.assign(host.tools.env, { YUNTA_CONNECTOR_CATALOG: config });
  await host.restart();
  const install = button("Install Beacon");
  await expect(install).toHaveAccessibleDescription(label);
  await expect(page.locator('img[src^="data:image/png;base64,"]').first()).toHaveJSProperty(
    "naturalWidth",
    64,
  );
  await capture(page, info.project.name, "external");
  const listed = await connector(page, name);
  expect(listed.publisher).toBe("Example Labs");
  expect(JSON.stringify(listed)).not.toContain(base);
  const original = fs.readFileSync(binary);
  fs.appendFileSync(binary, "\n");
  const denied = await rpc(page, "connector.install", { name, revision: listed.revision });
  expect(denied.error.data.rule).toBe("connector_download");
  fs.writeFileSync(binary, original);
  await install.click();
  await expect(
    page.getByRole("heading", { name: "Beacon", exact: true }),
  ).toHaveAccessibleDescription(label);
  await capture(page, info.project.name, "external-setup");
  const secret = "demo-webhook-secret";
  await page.getByLabel("Client ID", { exact: true }).fill("beacon-demo");
  await page.getByLabel("Client secret", { exact: true }).fill("demo-client-secret");
  await page.getByLabel("Webhook secret", { exact: true }).fill(secret);
  await button("Connect demo account").click();
  await expect(page.getByText("Beacon connected.", { exact: true })).toBeVisible({
    timeout: 20_000,
  });
  await openProject(page);
  await (await incomingRequests(page)).getByRole("button", { name: /^Link / }).click();
  await page.getByRole("checkbox", { name: "Harbor", exact: true }).check();
  await button("Save links").click();
  await expect(page.getByText("Links saved.", { exact: true })).toBeVisible({ timeout: 20_000 });
  await page.getByRole("link", { name: "Manage accounts" }).click();
  await button("Configure Beacon").click();

  const preferences = page.getByRole("combobox", { name: "Events to receive", exact: true });
  const required = page.getByRole("checkbox", { name: "Require a project", exact: true });
  await expect(preferences).toHaveValue("all");
  await expect(required).not.toBeChecked();
  await preferences.selectOption({ label: "Alerts only" });
  await required.check();
  await button("Save changes").click();
  await expect(page.getByText("Settings saved.", { exact: true })).toBeVisible({ timeout: 20_000 });
  const settings = await connection(page, name);
  expect(settings.state).toBe("running");
  expect(settings.options).toEqual({ events: "alerts", require_project: true });
  expect(JSON.stringify(settings)).not.toContain(secret);
  for (const options of [
    { events: "other", require_project: true },
    { events: "all", require_project: "true" },
    { events: "all", require_project: true, unexpected: "text" },
    { events: "all" },
  ]) {
    const invalid = await rpc(page, "connector.configure", {
      connection: settings.id,
      revision: settings.revision,
      routes: {},
      options,
    });
    expect(invalid.error.data.rule).toBe("connector_settings");
  }
  expect((await connection(page, name)).policy.routes).toEqual(settings.policy.routes);
  const listener = settings.listeners[0];
  if (!listener?.callback) throw new Error("Missing demo callback");
  const url = new URL(`${listener.callback}/beacon/events`, page.url());
  const payload = JSON.stringify({ project: "HARBOR", kind: "alert" });
  const deliver = (body: string, signed = body) =>
    fetch(url, {
      method: "POST",
      headers: {
        "x-forwarded-proto": "https",
        "x-beacon-signature": `sha256=${createHmac("sha256", secret).update(signed).digest("hex")}`,
      },
      body,
    });
  expect((await deliver("modified", payload)).status).toBe(401);
  expect((await deliver(JSON.stringify({ project: "HARBOR", kind: "note" }))).status).toBe(204);
  expect((await deliver(JSON.stringify({ kind: "alert" }))).status).toBe(422);
  expect((await connection(page, name)).listeners[0]?.received).toBe(false);
  expect((await deliver(payload)).status).toBe(202);
  await expect(page.getByText("Webhook verified", { exact: true })).toBeVisible({
    timeout: 15_000,
  });
  await capture(page, info.project.name, "external-linked");
  prepare("Other publisher");
  await host.restart();
  const replacement = await connector(page, name);
  expect(replacement.state).toBe("needs_update");
  const blocked = await rpc(page, "connector.install", { name, revision: replacement.revision });
  expect(blocked.error.data.rule).toBe("connector_settings");
  prepare("Example Labs");
  await host.restart();
  await button("Configure Beacon").click();
  await expect(preferences).toHaveValue("alerts");
  await expect(required).toBeChecked();
  await revoke(page);
  await button("Uninstall Beacon").click();
  await page.getByRole("dialog").getByRole("button", { name: "Uninstall Beacon" }).click();
  await expect(button("Install Beacon")).toBeVisible();
  expect(host.tools.store.count()).toBe(0);
});
