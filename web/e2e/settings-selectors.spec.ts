import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { expect, type Page, test } from "@playwright/test";
import {
  type DaemonHandle,
  initGitRepo,
  makeShortTmpDir,
  mintLocalOpenUrl,
  startLocalDaemon,
  stopLocalDaemon,
} from "./daemon";
import { accessible } from "./runWindow";

function unobscured(element: Element) {
  const rect = element.getBoundingClientRect();
  return element.contains(
    document.elementFromPoint(rect.left + rect.width / 2, rect.top + rect.height / 2),
  );
}

async function category(page: Page, name: string) {
  const picker = page.getByLabel("Configuration category");
  await expect(page.getByRole("heading", { name: /^(Project|Agents)$/ })).toBeVisible();
  await expect(picker).toBeAttached();
  if (await picker.isVisible()) await picker.selectOption({ label: name });
  else await page.getByRole("button", { name, exact: true }).first().click();
}

async function capture(page: Page, project: string, step: string) {
  const dir = process.env.YUNTA_E2E_SCREENSHOT_DIR;
  if (dir)
    await page.screenshot({
      path: path.join(dir, `${project}-settings-${step}.png`),
      animations: "disabled",
      scale: "css",
    });
  expect(
    await page.evaluate(() => document.documentElement.scrollWidth - innerWidth),
  ).toBeLessThanOrEqual(1);
}

test("saves commands and limits in Project and the profile fallback order in Agents", async ({
  page,
}, info) => {
  test.setTimeout(60_000);
  const root = makeShortTmpDir("settings-");
  const repoDir = path.join(root, "repo");
  const config = path.join(repoDir, ".yunta/config.yaml");
  let daemon: DaemonHandle | null = null;
  const errors: string[] = [];
  page.on("pageerror", (e) => errors.push(e.message));
  try {
    initGitRepo(repoDir);
    fs.mkdirSync(path.dirname(config), { recursive: true });
    fs.writeFileSync(
      config,
      `# Keep the project note
project: { base: main }
limits: { visits: 3 }
commands:
  lint:
    cmd: |-
      echo one
      echo two
    repeatable: true
agent_profiles:
  builder: { provider: claude, model: sonnet, effort: high, fallback: [peer, backup] }
  peer: { provider: codex }
  backup: { provider: claude }
`,
    );
    execFileSync("git", ["add", ".yunta/config.yaml"], { cwd: repoDir });
    execFileSync("git", ["commit", "-qm", "Configure checks"], { cwd: repoDir });
    daemon = (
      await startLocalDaemon({
        repoDir,
        homeDir: path.join(root, "home"),
        sockPath: path.join(root, "s.sock"),
        logPath: path.join(root, "log"),
      })
    ).handle;
    await page.goto(mintLocalOpenUrl(daemon), { waitUntil: "networkidle" });
    await page.goto(new URL("/settings/project", page.url()).toString(), {
      waitUntil: "networkidle",
    });
    const menu = page.getByRole("button", { name: "Settings", exact: true });
    const choose = async (name: string) => {
      if (await menu.isVisible()) await menu.click();
      await page.getByRole("navigation", { name: "Settings" }).getByRole("link", { name }).click();
    };
    await choose("Appearance");
    await expect(page.getByLabel("Theme", { exact: true })).toBeVisible();
    await choose("Linked accounts");
    await expect(page.getByRole("button", { name: "Link account" })).toBeVisible();
    await choose("Connectors");
    await expect(page.getByRole("button", { name: "Refresh connectors" })).toBeVisible();
    await choose("Project");
    const save = page.getByRole("button", { name: "Save", exact: true });
    await page.getByRole("button", { name: "Advanced YAML" }).click();
    const yaml = page.getByLabel("project configuration YAML");
    const before = fs.readFileSync(config, "utf8");
    await expect(yaml).toHaveValue(before);
    await yaml.fill("project: [");
    await expect(yaml).toHaveAttribute("aria-invalid", "true");
    await accessible(page);
    await expect(save).toBeDisabled();
    expect(fs.readFileSync(config, "utf8")).toBe(before);
    await yaml.fill(before);
    await expect(yaml).toHaveAttribute("aria-invalid", "false");
    await page.getByRole("button", { name: "Fields", exact: true }).click();
    await category(page, "Commands");
    await page.getByRole("button", { name: /lint.*echo/ }).click();
    const cmd = page.getByLabel("Command", { exact: true });
    await expect(cmd).toHaveValue("echo one\necho two");
    await cmd.fill("");
    await expect(cmd).toHaveAttribute("aria-invalid", "true");
    await expect(save).toBeDisabled();
    await choose("Connectors");
    await page
      .getByRole("dialog", { name: "Discard unsaved changes?" })
      .getByRole("button", { name: "Cancel" })
      .click();
    if (await menu.isVisible()) await expect(menu).toBeFocused();
    await expect(cmd).toHaveValue("");
    await category(page, "Limits");
    await page.getByRole("button", { name: "Fix command · lint" }).click();
    await expect(cmd).toBeFocused();
    await expect(cmd).toBeInViewport();
    const script = "echo first\n\necho second # keep this";
    await cmd.fill(script);
    await expect(save).toBeEnabled();
    await capture(page, info.project.name, "command");
    await category(page, "Limits");
    const visits = page.getByLabel("Step visits", { exact: true });
    await expect(visits).toHaveValue("3");
    await visits.selectText();
    await visits.press("-");
    await expect(visits).toHaveAttribute("aria-invalid", "true");
    await expect(save).toBeDisabled();
    await capture(page, info.project.name, "invalid-limit");
    const problem = page.getByText("Enter a whole number using digits only.", { exact: true });
    await expect.poll(() => problem.evaluate(unobscured)).toBe(true);
    await expect(visits).toBeFocused();
    await visits.fill("4");
    await expect(save).toBeEnabled();
    await visits.evaluate((input) => input.scrollIntoView({ block: "start" }));
    await expect.poll(() => save.evaluate(unobscured)).toBe(true);
    await capture(page, info.project.name, "limits");
    await page.getByRole("button", { name: "Review changes" }).click();
    const diff = page.getByRole("dialog", { name: "Review changes" });
    await expect(diff).toBeInViewport();
    const settings = diff.getByRole("list", { name: "Changed settings" });
    await expect(settings.getByText("Step visits")).toBeVisible();
    await expect(settings.getByText("lint", { exact: true })).toBeVisible();
    await expect(settings.getByText("Command text", { exact: true })).toBeVisible();
    await expect(settings).not.toContainText("echo first");
    await expect(diff.getByText(/Keep the project note/)).toHaveCount(0);
    await capture(page, info.project.name, "review");
    await diff.getByRole("button", { name: "Show YAML changes" }).click();
    await expect(diff).toContainText("visits");
    await capture(page, info.project.name, "diff");
    await diff.getByRole("button", { name: "Back to settings" }).click();
    await expect(page.getByRole("button", { name: "Validate", exact: true })).toHaveCount(0);
    await save.click({ timeout: 5000 });
    await expect(page.getByText("Configuration saved.", { exact: true })).toBeInViewport();
    expect(fs.readFileSync(config, "utf8")).toContain("# Keep the project note");
    await page.reload({ waitUntil: "networkidle" });
    await category(page, "Limits");
    await expect(visits).toHaveValue("4");
    await choose("Agents");
    const layer = page.getByRole("combobox", { name: "Settings for" });
    await expect(layer).toHaveValue("person");
    await layer.selectOption("project");
    await expect(layer).toHaveValue("project");
    await category(page, "Agent profiles");
    const identity = page.getByRole("button", { name: "Edit identity for builder" });
    const personality = page.getByRole("textbox", { name: "Personality" });
    const guidance = "State your assumptions.\nAsk for evidence before making a claim.";
    await identity.click();
    await page.getByRole("radio", { name: "Cat" }).click();
    await page.keyboard.down("ArrowRight");
    await expect(page.getByRole("radio", { name: "Owl" })).toBeChecked();
    await page.keyboard.up("ArrowRight");
    await personality.fill(guidance);
    await capture(page, info.project.name, "identity");
    await page.getByRole("button", { name: "Done", exact: true }).click();
    const order = page.getByRole("button", { name: /^If builder can't run: / });
    await expect(order).toHaveAccessibleName("If builder can't run: peer, then backup");
    await order.click();
    const move = page.getByRole("button", { name: "Move backup up" });
    await move.press("Enter");
    await expect(move).toBeDisabled();
    await expect(move).toBeFocused();
    await capture(page, info.project.name, "order");
    await page.keyboard.press("Escape");
    await expect(order).toHaveAccessibleName("If builder can't run: backup, then peer");
    await expect(save).toBeEnabled();
    await page.getByRole("button", { name: "Review changes" }).click();
    await expect(settings.getByText("builder", { exact: true })).toBeVisible();
    await expect(settings).toContainText("Icon · Personality · Fallback profiles");
    await diff.getByRole("button", { name: "Back to settings" }).click();
    await save.click();
    await expect(page.getByText("Configuration saved.", { exact: true })).toBeVisible();
    await page.reload({ waitUntil: "networkidle" });
    await expect(layer).toHaveValue("project");
    await category(page, "Agent profiles");
    await expect(order).toHaveAccessibleName("If builder can't run: backup, then peer");
    await identity.click();
    await expect(page.getByRole("radio", { name: "Owl" })).toBeChecked();
    await expect(personality).toHaveValue(guidance);
    await page.keyboard.press("Escape");
    await choose("Project");
    await category(page, "Commands");
    await page.getByRole("button", { name: /lint.*echo/ }).click();
    await expect(cmd).toHaveValue(script);
    await category(page, "Limits");
    await visits.fill("5");
    await expect(save).toBeEnabled();
    const external = `${fs.readFileSync(config, "utf8")}\n# External change\n`;
    fs.writeFileSync(config, external);
    await save.click();
    const conflict = page.getByRole("button", { name: "Review conflict" });
    await expect(conflict).toBeInViewport();
    await capture(page, info.project.name, "conflict");
    await conflict.click();
    await expect(page.getByRole("button", { name: "Reload disk version" })).toBeInViewport();
    await expect(visits).toHaveValue("5");
    expect(fs.readFileSync(config, "utf8")).toBe(external);
    expect(errors).toEqual([]);
  } finally {
    await stopLocalDaemon(daemon);
    fs.rmSync(root, { recursive: true, force: true });
  }
});
