// Reached by: `crates/domain/src/settings.rs`, `crates/server/src/dispatch/defaults.rs`, `web/src/features/settings/`.
import fs from "node:fs";
import path from "node:path";
import { expect, type Locator, type Page } from "@playwright/test";
import { capture } from "./capture";
import { rpc } from "./connectorHost";
import { initGitRepo } from "./daemon";
import { testOver, type Yunta } from "./ownDaemon";
import { accessible, overflowOf } from "./runWindow";
import { settingsTopic } from "./settingsTopics";

const config = "project: { base: main }\n";
const test = testOver({ config });
test.setTimeout(120000);

async function register(page: Page, yunta: Yunta) {
  const api = path.resolve(yunta.checkout, "../api");
  initGitRepo(api);
  fs.mkdirSync(path.join(api, ".yunta"), { recursive: true });
  const file = path.join(api, ".yunta/config.yaml");
  fs.writeFileSync(file, config);
  const reply = await rpc(page, "project.add", { name: "api", path: api, create_only: true });
  expect(reply.error).toBeUndefined();
  return () => fs.readFileSync(file, "utf8");
}

async function save(page: Page, name = "Save") {
  const button = page.getByRole("button", { name, exact: true });
  await button.click();
  await expect(page.getByText("Configuration saved.", { exact: true })).toBeVisible();
}

test("a switch shows the live value, pins it without a flip and can resume following", async ({
  page,
  yunta,
}) => {
  await yunta.start();
  const go = () =>
    page.goto(yunta.at("/settings/project?project=default"), { waitUntil: "networkidle" });
  await go();
  const toggle = page.getByRole("switch", { name: "Collect metrics" });
  const follow = page.getByRole("checkbox", { name: /Collect metrics/ });
  await expect(toggle).toBeDisabled();
  const original = await toggle.getAttribute("aria-checked");
  expect(["true", "false"]).toContain(original);
  const opposite = String(original !== "true");
  await expect(follow).toBeChecked();
  await expect(page.locator("option").filter({ hasText: /inherit/i })).toHaveCount(0);
  await toggle.scrollIntoViewIfNeeded();
  await accessible(page);
  await capture(page, "switch-default");
  await follow.press("Space");
  await expect(toggle).toBeEnabled();
  await expect(toggle).toHaveAttribute("aria-checked", original ?? "");
  await page.getByRole("button", { name: "Review changes" }).click();
  const review = page.getByRole("dialog", { name: "Review changes" });
  await expect(review).toContainText(original === "true" ? "On (default)" : "Off (default)");
  await review.getByRole("button", { name: "Back to settings" }).click();
  await save(page);
  const value = () => yunta.config().match(/enabled["']?:\s*(true|false)/)?.[1];
  expect(value()).toBe(original);
  await go();
  await expect(follow).not.toBeChecked();
  await expect(toggle).toBeEnabled();
  await toggle.press("Space");
  await expect(toggle).toHaveAttribute("aria-checked", opposite);
  await save(page);
  expect(value()).toBe(opposite);
  await go();
  await expect(toggle).toHaveAttribute("aria-checked", opposite);
  await follow.check();
  await expect(toggle).toHaveAttribute("aria-checked", original ?? "");
  await expect(toggle).toBeDisabled();
  await save(page);
  expect(yunta.config()).not.toContain("enabled");
  expect(yunta.config()).toContain("main");
});

test("an owner changes side chat once, both checkouts follow and only one opts out", async ({
  page,
  yunta,
}) => {
  await yunta.start();
  const api = await register(page, yunta);
  const visit = async (project?: string) => {
    await page.goto(
      yunta.at(
        project
          ? `/settings/project?owner=personal&project=${project}`
          : "/settings/execution?owner=personal",
      ),
      { waitUntil: "networkidle" },
    );
    await settingsTopic(page, project ? "Agents" : "Side chat");
  };
  const toggle = page.getByRole("switch", { name: "Answer questions" });
  const follow = page.getByRole("checkbox", { name: /Answer questions/ });
  await visit();
  await expect(toggle).toBeChecked();
  await follow.uncheck();
  await save(page, "Save for Personal");
  for (const project of ["default", "api"]) {
    await visit(project);
    await expect(toggle).toBeChecked();
    await expect(toggle).toBeDisabled();
    await expect(follow).toHaveAccessibleName("Use personal default · Answer questions");
    await expect(follow).toBeChecked();
  }
  await toggle.scrollIntoViewIfNeeded();
  const switchEdge = () => toggle.evaluate((el) => el.getBoundingClientRect().right);
  const edge = await switchEdge();
  await capture(page, "switch-follows");
  // A locator click can scroll a covered switch back into view before the assertion.
  const pressCenter = async (control: Locator) => {
    const box = await control.boundingBox();
    if (!box) throw new Error("The setting has no visible control");
    const x = box.x + box.width / 2;
    const y = box.y + box.height / 2;
    if (test.info().project.use.hasTouch) await page.touchscreen.tap(x, y);
    else await page.mouse.click(x, y);
  };
  await follow.scrollIntoViewIfNeeded();
  const viewport = page.viewportSize();
  if (viewport && viewport.width >= 1024) {
    const bottom = await follow.evaluate((el) => el.getBoundingClientRect().bottom);
    await page.setViewportSize({ width: viewport.width, height: Math.ceil(bottom + 24) });
  }
  await pressCenter(follow);
  await expect(toggle).toBeEnabled();
  await expect(toggle).toBeChecked();
  await expect(page.getByRole("button", { name: "Save", exact: true })).toBeEnabled();
  await expect(toggle).toBeInViewport({ ratio: 1 });
  await capture(page, "switch-editable");
  await pressCenter(toggle);
  await expect(toggle).not.toBeChecked();
  if (viewport) await page.setViewportSize(viewport);
  await toggle.scrollIntoViewIfNeeded();
  expect(await overflowOf(page)).toBeLessThanOrEqual(1);
  await expect(page.getByRole("button", { name: "Save", exact: true })).toBeEnabled();
  await capture(page, "switch-exception");
  await save(page);
  expect(api()).toMatch(/enabled["']?:\s*false/);
  expect(yunta.config()).toBe(config);
  await visit("default");
  await expect(toggle).toBeChecked();
  await visit("api");
  await follow.check();
  await expect(toggle).toBeChecked();
  await save(page);
  expect(api()).not.toContain("enabled");
  await visit();
  await toggle.click();
  await save(page, "Save for Personal");
  for (const project of ["api", "default"]) {
    await visit(project);
    await expect(toggle).not.toBeChecked();
    await expect(toggle).toBeDisabled();
    await expect(follow).toHaveCount(0);
    await expect(page.getByText(/turned the side chat off/i)).toBeVisible();
    await expect(toggle).not.toHaveAccessibleDescription(/inherited from shared defaults/i);
    if (project === "api") {
      await toggle.scrollIntoViewIfNeeded();
      await capture(page, "switch-restricted");
      expect(await switchEdge()).toBeCloseTo(edge, 0);
    }
  }
  expect(yunta.config()).toBe(config);
  expect(api()).not.toContain("enabled");
});

test("an alias names the shared checkout in the editor and the save review", async ({
  page,
  yunta,
}) => {
  await yunta.start();
  const reply = await rpc(page, "project.add", {
    name: "alias",
    path: yunta.checkout,
    create_only: true,
  });
  expect(reply.error).toBeUndefined();
  await page.goto(yunta.at("/settings/project?project=alias&owner=personal"));
  await expect(page.getByText(/This checkout also serves repo/)).toBeVisible();
  await page.getByRole("textbox", { name: "Base branch", exact: true }).fill("work");
  await page.getByRole("button", { name: "Review changes" }).click();
  const dialog = page.getByRole("dialog", { name: "Review changes" });
  await expect(dialog).toContainText("Shared checkout · alias, repo");
  await dialog.getByRole("button", { name: "Back to settings" }).click();
  await page.getByRole("button", { name: "Discard", exact: true }).click();
  expect(yunta.config()).toBe(config);
});

test("a settings draft stays with its owner and an old project link never silently changes owner", async ({
  page,
  yunta,
}, info) => {
  test.skip(info.project.name !== "chromium-desktop", "One local daemon exercises owner changes.");
  await yunta.start();
  await register(page, yunta);
  const result = await rpc(page, "organization.save", {
    organization: { id: "acme", name: "Acme", owners: ["nora"], projects: ["api"] },
  });
  expect(result.error).toBeUndefined();
  const go = (url: string) => page.goto(yunta.at(`/settings/${url}`), { waitUntil: "networkidle" });
  await go("execution");
  const owner = page.getByRole("combobox", { name: "Settings owner" });
  await expect(page.getByText("Choose an owner", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Add agent profile" })).toHaveCount(0);
  await owner.selectOption("organization:acme");
  await settingsTopic(page, "Side chat");
  const toggle = page.getByRole("switch", { name: "Answer questions" });
  await page.getByRole("checkbox", { name: /Answer questions/ }).uncheck();
  await toggle.click();
  await expect(page.getByRole("button", { name: "Save for Acme" })).toBeEnabled();
  await owner.selectOption("personal");
  const dialog = page.getByRole("dialog", { name: "Discard unsaved changes?" });
  await expect(dialog).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(owner).toHaveValue("organization:acme");
  await expect(toggle).not.toBeChecked();
  await save(page, "Save for Acme");
  await owner.selectOption("personal");
  await expect(owner).toHaveValue("personal");
  await expect(page.getByText("All personal projects.", { exact: false })).toBeVisible();
  await settingsTopic(page, "Side chat");
  await expect(toggle).toBeChecked();
  await go("project?project=api&owner=personal");
  await expect(page.getByRole("heading", { name: "Project ownership changed" })).toBeVisible();
  await expect(page.getByRole("textbox", { name: "Base branch" })).toHaveCount(0);
  await page.getByRole("link", { name: "Open api in Acme" }).click();
  await settingsTopic(page, "Agents");
  await expect(toggle).toBeDisabled();
  await expect(toggle).not.toBeChecked();
  await expect(page.getByRole("link", { name: "Back to projects" })).toHaveAttribute(
    "href",
    /owner=organization(%3A|:)acme/i,
  );
});
