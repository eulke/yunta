import { expect, type Page } from "@playwright/test";
import { capture } from "./capture";
import { unreadable } from "./fits";
import { testOver } from "./ownDaemon";
import { accessible, overflowOf } from "./runWindow";
import { settingsTopic } from "./settingsTopics";

const test = testOver({
  config: `project: { base: main }
agent_profiles:
  auditor: { provider: claude, model: haiku }
assignments: { reviewer: auditor }
commands: { lint: "echo lint" }
`,
  workflows: {},
});
test.setTimeout(90000);
test.use({ actionTimeout: 10000 });

async function fits(page: Page, name: string) {
  await accessible(page);
  expect(await overflowOf(page)).toBeLessThanOrEqual(1);
  expect(await unreadable(page, ".settings-tools")).toEqual([]);
  await capture(page, `settings-${name}`);
}

test("a single set of sections follows the form width, history, search and the editing scope", async ({
  page,
  yunta,
}, info) => {
  await yunta.start();
  await page.goto(yunta.at("/settings/project"), { waitUntil: "networkidle" });
  const scope = page.getByRole("combobox", { name: "Settings for" });
  const search = page.getByRole("searchbox", { name: "Search settings" });
  const picker = page.getByRole("combobox", { name: "Configuration category" });
  const tabs = page.getByRole("tablist", { name: "Settings sections" });
  const panel = (name: string) => page.getByRole("tabpanel", { name, exact: true });
  const tab = (name: string) => page.getByRole("tab", { name, exact: true });
  await expect(panel("General")).toBeVisible();
  await expect(page.getByRole("heading", { name: "Pull requests", exact: true })).toBeVisible();
  await expect(scope).toHaveValue("project");
  await fits(page, "project");
  const navigation = page.getByRole("navigation", { name: "Settings", exact: true });
  const menu = page.getByRole("button", { name: "Settings", exact: true });
  await expect(navigation.or(menu)).toHaveCount(1);
  if (await tabs.isVisible()) {
    await expect(picker).toHaveCount(0);
    await expect(tabs.getByRole("tab")).toHaveText([
      "General",
      "Commands",
      "Environment",
      "Permissions",
      "Limits",
    ]);
    await tab("General").press("ArrowRight");
    await expect(tab("Commands")).toBeFocused();
    await expect(panel("Commands")).toBeVisible();
    await tab("Commands").press("End");
    await expect(tab("Limits")).toBeFocused();
    await expect(panel("Limits")).toBeVisible();
    await tab("Limits").press("Home");
    await expect(tab("General")).toBeFocused();
    await expect(panel("General")).toBeVisible();
  } else {
    await expect(picker).toBeVisible();
    await expect(tabs).toHaveCount(0);
  }
  await settingsTopic(page, "Environment");
  await expect(page).toHaveURL(/#environment$/);
  await fits(page, "environment");
  await settingsTopic(page, "Limits");
  await page.goBack();
  await expect(panel("Environment")).toBeVisible();
  await page.goForward();
  await expect(panel("Limits")).toBeVisible();
  await search.fill("base branch");
  const base = page.getByRole("textbox", { name: "Base branch", exact: true });
  await expect(base).toHaveValue("main");
  await fits(page, "search");
  await search.press("Escape");
  await expect(search).toBeFocused();
  await expect(panel("Limits")).toBeVisible();
  await scope.selectOption("person");
  await expect(page).toHaveURL(/\/settings\/person#limits$/);
  await expect(panel("Limits")).toBeVisible();
  await scope.selectOption("project");
  await expect(page).toHaveURL(/\/settings\/project#limits$/);
  await settingsTopic(page, "General");
  await base.fill("stable");
  const save = page.getByRole("button", { name: "Save", exact: true });
  await expect(save).toBeEnabled();
  await settingsTopic(page, "Commands");
  await scope.selectOption("person");
  const leave = page.getByRole("dialog", { name: "Discard unsaved changes?" });
  await leave.getByRole("button", { name: "Cancel" }).click();
  await expect(scope).toHaveValue("project");
  await expect(panel("Commands")).toBeVisible();
  await settingsTopic(page, "General");
  await expect(base).toHaveValue("stable");
  await save.click();
  await expect(page.getByText("Configuration saved.")).toBeVisible();
  expect(yunta.config()).toContain("stable");

  await page.goto(yunta.at("/settings/execution?layer=project#roles"), {
    waitUntil: "networkidle",
  });
  await expect(panel("Workflow roles")).toBeVisible();
  await expect(page.getByLabel("Agent profile for reviewer")).toHaveValue("auditor");
  await fits(page, "roles");
  await settingsTopic(page, "Agent profiles");
  await fits(page, "profiles");
  await settingsTopic(page, "Providers");
  await fits(page, "providers");
  await settingsTopic(page, "Side chat");
  await fits(page, "side-chat");
  if (info.project.name.endsWith("desktop")) {
    await page.emulateMedia({ colorScheme: "dark" });
    for (const width of [1440, 1024, 900, 768, 390, 320]) {
      await page.setViewportSize({ width, height: width > 800 ? 768 : 660 });
      await expect(panel("Side chat")).toBeVisible();
      await expect(tabs.or(picker)).toHaveCount(1);
      await fits(page, `adaptive-${width}`);
    }
    await settingsTopic(page, "Workflow roles");
    await fits(page, "compact-roles");
    await page.setViewportSize({ width: 1440, height: 900 });
    await expect(tab("Workflow roles")).toHaveAttribute("aria-selected", "true");
    await expect(panel("Workflow roles")).toBeVisible();
  }
});

test("a search leads to the matching tab in the same layer", async ({ page, yunta }) => {
  await yunta.start();
  await page.goto(yunta.at("/settings/project"), { waitUntil: "networkidle" });
  const search = page.getByRole("searchbox", { name: "Search settings" });
  const scope = page.getByRole("combobox", { name: "Settings for" });
  await search.fill("reviewer");
  await page.getByRole("link", { name: "Agents · Workflow roles" }).click();
  await expect(page.getByLabel("Agent profile for reviewer")).toHaveValue("auditor");
  await expect(scope).toHaveValue("project");
  await search.fill("commands");
  await page.getByRole("link", { name: "Project · Commands" }).click();
  await expect(page.getByRole("button", { name: /lint echo/ })).toBeVisible();
  await expect(scope).toHaveValue("project");
  await scope.selectOption("person");
  await expect(scope).toHaveValue("person");
  await search.fill("side chat");
  await page.getByRole("link", { name: "Agents · Side chat" }).click();
  await expect(scope).toHaveValue("person");
  await expect(page.getByRole("tabpanel", { name: "Side chat" })).toBeVisible();
  await search.fill("base branch");
  await page.getByRole("link", { name: "Project · General" }).click();
  await expect(page.getByRole("textbox", { name: "Base branch", exact: true })).toBeVisible();
  await expect(scope).toHaveValue("person");
  await expect(page.getByRole("heading", { name: "Pull requests", exact: true })).toHaveCount(0);
});

test("the Settings menu leads to one page per task and can be used with the keyboard", async ({
  page,
  yunta,
}) => {
  await yunta.start();
  await page.goto(yunta.at("/settings/project"), { waitUntil: "networkidle" });
  const menu = page.getByRole("button", { name: "Settings", exact: true });
  const navigation = page.getByRole("navigation", { name: "Settings", exact: true });
  const choose = async (name: string) => {
    if (await menu.isVisible()) await menu.press("Enter");
    await expect(navigation).toHaveCount(1);
    const link = navigation.getByRole("link", { name, exact: true });
    await link.press("Enter");
    await expect(page.getByRole("heading", { level: 1, name, exact: true })).toBeVisible();
    if (await menu.isVisible()) await expect(navigation).toHaveCount(0);
    else await expect(link).toHaveAttribute("aria-current", "page");
  };
  await expect(page.getByRole("heading", { name: "Project", level: 1 })).toBeVisible();
  for (const [name, slug] of [
    ["Connectors", "connectors"],
    ["Delivery", "delivery"],
    ["Linked accounts", "accounts"],
    ["Appearance", "appearance"],
    ["Connection & access", "access"],
    ["Server policy", "policy"],
  ] as const) {
    await choose(name);
    await expect(page).toHaveURL(new RegExp(`/settings/${slug}$`));
    await expect(page.getByRole("heading", { level: 1 })).toHaveCount(1);
    await accessible(page);
    expect(await overflowOf(page)).toBeLessThanOrEqual(1);
    await capture(page, `settings-${slug}`);
  }
});

test("the command palette finds the same destinations without listing the whole menu at rest", async ({
  page,
  yunta,
}) => {
  await yunta.start();
  await page.goto(yunta.at("/settings/access"), { waitUntil: "networkidle" });
  const active = page.getByRole("button", { name: /Switch project/ });
  await expect(active).toHaveAccessibleName("Switch project, repo");
  await expect(page.locator("main dd").filter({ hasText: /^repo$/ })).toBeVisible();
  const open = page.getByRole("button", { name: "Open command palette" });
  await open.click();
  const dialog = page.getByRole("dialog", { name: "Command palette" });
  const search = dialog.getByRole("combobox");
  await expect(search).toBeFocused();
  const roles = dialog.getByRole("option", {
    name: "Settings / Agents / Workflow roles",
    exact: true,
  });
  await expect(roles).toHaveCount(0);
  await search.fill("workflow roles");
  await roles.click();
  await expect(page.getByRole("tabpanel", { name: "Workflow roles" })).toBeVisible();
  await open.click();
  await search.fill("settings");
  await expect(
    dialog.getByRole("option", { name: "Settings / Organization", exact: true }),
  ).toHaveCount(0);
  await expect(
    dialog.getByRole("option", { name: "Settings / Server policy", exact: true }),
  ).toBeVisible();
  await search.fill("forge");
  await dialog.getByRole("option", { name: "Settings / Delivery", exact: true }).click();
  await expect(page.getByRole("heading", { level: 1, name: "Delivery" })).toBeVisible();
});
