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

async function category(page: Page, name: string) {
  const picker = page.getByLabel("Configuration category");
  await expect(page.getByRole("heading", { name: "Configuration", exact: true })).toBeVisible();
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

test("edits command lines and a runner in the same draft, saves the exact values and reopens them", async ({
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
runners:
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
    const save = page.getByRole("button", { name: "Save", exact: true });
    await category(page, "Commands");
    await page.getByRole("button", { name: /lint.*echo/ }).click();
    const cmd = page.getByLabel("Command", { exact: true });
    await expect(cmd).toHaveValue("echo one\necho two");
    await cmd.fill("");
    await expect(cmd).toHaveAttribute("aria-invalid", "true");
    await expect(save).toBeDisabled();
    await category(page, "Limits");
    await page.getByRole("button", { name: "Fix command · lint" }).click();
    await expect(cmd).toBeFocused();
    await expect(cmd).toBeInViewport();
    const script = "echo first\n\necho second # keep this";
    await cmd.fill(script);
    await expect(save).toBeEnabled();
    await capture(page, info.project.name, "command");
    await category(page, "Runners");
    await page.getByRole("button", { name: /builder.*claude/ }).click();
    const effort = page.getByLabel("Reasoning effort", { exact: true });
    await expect(effort).toHaveValue("high");
    await expect(effort.locator('option[value="ultra"]')).toHaveCount(0);
    const fallback = page.getByLabel("Add fallback");
    await expect(fallback.locator('option[value="builder"],option[value="peer"]')).toHaveCount(0);
    const move = page.getByRole("button", { name: "Move backup up" });
    await move.press("Enter");
    await expect(move).toBeDisabled();
    await expect(move).toBeFocused();
    await page.getByRole("combobox", { name: "Provider", exact: true }).selectOption("codex");
    const dialog = page.getByRole("dialog", { name: "Switch to codex?" });
    await expect(dialog).toContainText("sonnet");
    await capture(page, info.project.name, "review");
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect(page.getByLabel("Model", { exact: true })).toHaveValue("sonnet");
    await page.getByRole("combobox", { name: "Provider", exact: true }).selectOption("codex");
    await dialog.getByRole("button", { name: "Use automatic model" }).click();
    await expect(save).toBeEnabled();
    await expect(page.getByLabel("Model", { exact: true })).toHaveValue("");
    await fallback.scrollIntoViewIfNeeded();
    await capture(page, info.project.name, "order");
    await category(page, "Limits");
    const visits = page.getByLabel("Step visits", { exact: true });
    await expect(visits).toHaveValue("3");
    await visits.selectText();
    await visits.press("-");
    await expect(visits).toHaveAttribute("aria-invalid", "true");
    await expect(save).toBeDisabled();
    await capture(page, info.project.name, "invalid-limit");
    await visits.fill("4");
    await expect(save).toBeEnabled();
    await visits.evaluate((input) => input.scrollIntoView({ block: "start" }));
    await expect
      .poll(() =>
        save.evaluate((el) => {
          const rect = el.getBoundingClientRect();
          return el.contains(
            document.elementFromPoint(rect.left + rect.width / 2, rect.top + rect.height / 2),
          );
        }),
      )
      .toBe(true);
    await capture(page, info.project.name, "limits");
    await page.getByRole("button", { name: "Preview diff" }).click();
    const diff = page.getByRole("dialog", { name: "Diff preview before save" });
    await expect(diff).toBeInViewport();
    await expect(diff).toContainText("visits");
    await capture(page, info.project.name, "diff");
    await diff.getByRole("button", { name: "Back to settings" }).click();
    await page.getByRole("button", { name: "Validate", exact: true }).click();
    await expect(page.getByText("Configuration YAML is valid.", { exact: true })).toBeInViewport();
    await save.click({ timeout: 5000 });
    await expect(page.getByText("Configuration saved.", { exact: true })).toBeInViewport();
    expect(fs.readFileSync(config, "utf8")).toContain("# Keep the project note");
    await page.reload({ waitUntil: "networkidle" });
    await category(page, "Limits");
    await expect(visits).toHaveValue("4");
    await category(page, "Runners");
    await page.getByRole("button", { name: /builder.*codex.*Automatic/ }).click();
    await expect(page.getByRole("button", { name: "Move backup up" })).toBeDisabled();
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
