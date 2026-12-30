// A launch uses the workflow, branch and project chosen from the New run title.
// Reached by: `web/src/features/new-run/`, `web/src/components/AppShell.tsx`, `web/src/components/ProjectPicker.tsx`, `web/src/components/AddProjectForm.tsx`, `crates/server/src/dispatch.rs`.

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { expect, test } from "@playwright/test";
import { capture } from "./capture";
import { rpc } from "./connectorHost";
import {
  buildIsolatedEnv,
  type DaemonHandle,
  initGitRepo,
  makeShortTmpDir,
  mintLocalOpenUrl,
  startLocalDaemon,
  stopLocalDaemon,
  WEB_DIST,
  YUNTA_BIN,
} from "./daemon";
import { projectRow } from "./projectSwitcher";
import { accessible, overflowOf, runWindow } from "./runWindow";

function checkout(cwd: string, workflow: string, base: string) {
  initGitRepo(cwd);
  const git = (...args: string[]) => execFileSync("git", args, { cwd });
  fs.mkdirSync(path.join(cwd, ".yunta/workflows"), { recursive: true });
  fs.writeFileSync(path.join(cwd, ".yunta/config.yaml"), `project: { base: ${base} }\n`);
  fs.writeFileSync(
    path.join(cwd, `.yunta/workflows/${workflow}.yaml`),
    `version: 1
inputs: { request: { type: text } }
defaults:
  on_failure: { "*": ask }
nodes:
  ${workflow}:
    kind: gate
    ask: always
    options: [{ id: ok, label: Accept }]
`,
  );
  git("add", ".yunta");
  git("commit", "-qm", `Set up ${workflow}`);
  if (base !== "main") git("branch", "-m", base);
  return git("rev-parse", base).toString().trim();
}

test("switches checkouts in the New run title and starts the selected workflow", async ({
  page,
}) => {
  test.skip(
    !fs.existsSync(YUNTA_BIN) || !fs.existsSync(path.join(WEB_DIST, "index.html")),
    "Requires the daemon and packaged web app",
  );
  const root = fs.realpathSync(makeShortTmpDir("yunta-new-"));
  const repoDir = path.join(root, "Yunta");
  const shop = path.join(root, "store");
  let daemon: DaemonHandle | null = null;
  try {
    checkout(repoDir, "review", "main");
    const release = checkout(shop, "publish", "release");
    const { handle } = await startLocalDaemon({
      repoDir,
      homeDir: path.join(root, "home"),
      sockPath: path.join(root, "s.sock"),
      logPath: path.join(root, "daemon.log"),
    });
    daemon = handle;
    const projectCommand = (...command: string[]) =>
      execFileSync(YUNTA_BIN, ["--socket", handle.sockPath, "project", ...command], {
        cwd: repoDir,
        env: buildIsolatedEnv(handle),
      });
    await page.goto(mintLocalOpenUrl(handle));
    await page.getByRole("link", { name: "New run", exact: true }).click();
    const heading = page.getByRole("heading", { level: 1 });
    const titleButton = (name: string) => heading.getByRole("button", { name, exact: true });
    const request = page.getByRole("textbox", { name: "Request" });
    const picker = page.getByRole("dialog", { name: "Switch project" });
    await expect(heading).toHaveAccessibleName("New run in Yunta from main");
    await request.fill("Check the local changes");
    await capture(page, "new-run-single-project");
    await expect(titleButton("Yunta")).toBeVisible();
    await titleButton("Yunta").press("Enter");
    await expect(projectRow(page, "Yunta")).toHaveAttribute("aria-current", "true");
    await page.keyboard.press("Escape");
    await expect(titleButton("Yunta")).toBeFocused();
    await titleButton("main").press("Enter");
    await expect(page.getByRole("dialog", { name: "Start from" })).toBeVisible();
    if (await titleButton("Yunta").isVisible()) await titleButton("Yunta").click();
    else {
      await page.keyboard.press("Escape");
      await titleButton("Yunta").press("Enter");
    }
    await expect(picker).toBeVisible();
    await expect(page.getByRole("dialog", { includeHidden: true })).toHaveCount(1);
    projectCommand("remove", "default");
    await picker.getByRole("button", { name: "Refresh" }).click();
    await expect(picker.getByText(/No projects are available/)).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(titleButton("Choose project")).toBeVisible();
    await expect(page.getByRole("button", { name: "Start run" })).toHaveCount(0);
    await capture(page, "new-run-empty-projects");
    await titleButton("Choose project").press("Enter");
    await picker.getByRole("button", { name: "Add project" }).click();
    await expect(picker.getByText("yunta project add shop /srv/shop")).toBeVisible();
    const projectName = picker.getByRole("textbox", { name: "Project name" });
    await expect(projectName).toBeFocused();
    await projectName.fill("mirror");
    const checkoutPath = picker.getByRole("textbox", { name: "Checkout path" });
    await checkoutPath.fill(path.join(root, "missing"));
    await checkoutPath.press("Enter");
    await expect(picker.getByRole("alert")).toContainText(/existing checkout/);
    // Another client takes the name after this picker reads the registry.
    await checkoutPath.fill(shop);
    projectCommand("add", "mirror", repoDir);
    await checkoutPath.press("Enter");
    await expect(picker.getByRole("alert")).toContainText(/already/);
    await expect(checkoutPath).toHaveValue(shop);
    await projectName.fill("shop");
    const shortcut = path.join(root, "shop-link");
    fs.symlinkSync(shop, shortcut, "dir");
    await checkoutPath.fill(shortcut);
    await accessible(page);
    await expect(overflowOf(page)).resolves.toBeLessThanOrEqual(1);
    await capture(page, "new-run-register-project");
    await checkoutPath.press("Enter");
    await expect(heading).toHaveAccessibleName("New run in shop from release");
    await expect(request).toHaveValue("");
    await titleButton("shop").press("Enter");
    projectCommand("add", "default", repoDir);
    await picker.getByRole("button", { name: "Refresh" }).click();
    await expect(projectRow(page, "mirror")).toContainText(repoDir);
    await expect(projectRow(page, "Yunta")).toContainText(repoDir);
    await expect(projectRow(page, "shop")).toHaveAttribute("aria-current", "true");
    await accessible(page);
    await expect(overflowOf(page)).resolves.toBeLessThanOrEqual(1);
    await capture(page, "new-run-projects");
    await projectRow(page, "mirror").click();
    await expect(heading).toHaveAccessibleName("New run in mirror from main");
    await expect(request).toHaveValue("");
    await titleButton("mirror").click();
    await projectRow(page, "Yunta").click();
    await expect(request).toHaveValue("Check the local changes");
    await titleButton("Yunta").press("Enter");
    const find = picker.getByRole("searchbox", { name: "Find project" });
    await find.fill("/STORE");
    await expect(projectRow(page, "mirror")).toHaveCount(0);
    await find.press("Tab");
    await expect(projectRow(page, "shop")).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(heading).toHaveAccessibleName("New run in shop from release");
    await expect(page.getByRole("button", { name: "Switch project, shop" })).toBeVisible();
    await expect(request).toHaveValue("");
    await expect(page.getByRole("list", { name: "Steps" })).toContainText("publish");
    await request.fill("Check the storefront");
    await capture(page, "new-run-switched");
    await page.getByRole("button", { name: "Start run", exact: true }).click();
    await expect(page).toHaveURL(/\/runs\/[0-9A-Z]+/, { timeout: 15_000 });
    const run = new URL(page.url()).pathname.split("/")[2] ?? "";
    const { result } = await rpc(page, "run.get", { run_id: run });
    expect(result).toMatchObject({
      base_sha: release,
      workflow: "publish",
      request: "Check the storefront",
    });
    const { evidence, reads } = runWindow(page);
    await reads("Details");
    const facts = evidence.locator(".run-facts > div");
    await expect(facts.filter({ hasText: /^Project/ })).toHaveText("Projectshop");
    await expect(facts.filter({ hasText: /^Workflow/ })).toContainText("publish");
    await expect(overflowOf(page)).resolves.toBeLessThanOrEqual(1);
  } finally {
    await stopLocalDaemon(daemon);
    fs.rmSync(root, { recursive: true, force: true });
  }
});
