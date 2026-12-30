import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { expect, test } from "@playwright/test";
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
import { runWindow } from "./runWindow";

function commitAll(repoDir: string, message: string): void {
  execFileSync("git", ["add", "-A"], { cwd: repoDir, stdio: "pipe" });
  execFileSync("git", ["commit", "-q", "-m", message], { cwd: repoDir, stdio: "pipe" });
}

test.describe("Guided Onboarding & Maintenance Migrations", () => {
  test("creates a workspace across registered projects and starts the selected repository after reload", async ({
    page,
  }) => {
    test.skip(
      !fs.existsSync(YUNTA_BIN) || !fs.existsSync(path.join(WEB_DIST, "index.html")),
      "Requires compiled yunta binary and built target/web-dist bundle",
    );
    const root = makeShortTmpDir("yunta-scope-");
    const repoDir = path.join(root, "primary");
    const options = {
      repoDir,
      homeDir: path.join(root, "home"),
      sockPath: path.join(root, "s.sock"),
      logPath: path.join(root, "daemon.log"),
    };
    let daemon: DaemonHandle | null = null;
    try {
      for (const repo of ["primary", "api", "frontend"]) {
        const cwd = path.join(root, repo);
        initGitRepo(cwd);
        fs.mkdirSync(path.join(cwd, ".yunta/workflows"), { recursive: true });
        fs.writeFileSync(path.join(cwd, ".yunta/config.yaml"), "project:\n  base: main\n");
        fs.writeFileSync(
          path.join(cwd, ".yunta/workflows/review.yaml"),
          [
            "version: 1",
            "description: Review this project",
            "defaults:",
            '  on_failure: { "*": ask }',
            "nodes:",
            "  review:",
            "    kind: gate",
            "    ask: always",
            "    options:",
            "      - { id: ok, label: Approve }",
            "",
          ].join("\n"),
        );
        commitAll(cwd, "add review workflow");
      }
      daemon = (await startLocalDaemon(options)).handle;
      const errors: string[] = [];
      page.on("pageerror", (error) => errors.push(error.message));
      await page.goto(mintLocalOpenUrl(daemon));
      const picker = page.getByRole("dialog", { name: "Switch project" });
      await page.getByRole("button", { name: "Switch project, primary", exact: true }).click();
      await expect(picker.getByRole("searchbox")).toHaveCount(0);
      await picker.getByRole("button", { name: "Add project" }).click();
      await expect(picker.getByText("yunta project add shop /srv/shop")).toBeVisible();
      for (const project of ["api", "frontend"]) {
        execFileSync(
          YUNTA_BIN,
          ["--socket", daemon.sockPath, "project", "add", project, path.join(root, project)],
          {
            cwd: repoDir,
            env: buildIsolatedEnv(daemon),
            stdio: "pipe",
          },
        );
      }
      await picker.getByRole("button", { name: "Refresh" }).click();
      await expect(projectRow(page, "api")).toBeVisible();
      await expect(projectRow(page, "primary")).toHaveAttribute("aria-current", "true");
      await picker.getByRole("tab", { name: "Workspaces" }).click();
      await page.getByRole("button", { name: "New workspace" }).click();
      const editor = page.getByRole("dialog", { name: "New workspace" });
      await editor.getByLabel("Name", { exact: true }).fill("Shop");
      await editor.getByRole("checkbox", { name: "api" }).check();
      await editor.getByRole("checkbox", { name: "frontend" }).check();
      await editor.getByRole("button", { name: "Create workspace" }).click();
      await projectRow(page, "api", "Shop").click();
      const trigger = page.getByRole("button", { name: "Switch project, api in Shop" });
      await expect(trigger).toBeFocused();
      await trigger.press("Enter");
      await expect(projectRow(page, "api", "Shop")).toHaveAttribute("aria-current", "true");
      await expect(projectRow(page, "api")).not.toHaveAttribute("aria-current", "true");
      await projectRow(page, "frontend", "Shop").press("Enter");
      const project = page.getByRole("button", { name: "Switch project, frontend in Shop" });
      await expect(project).toBeFocused();
      await page.reload();
      await expect(project).toBeVisible();
      await page.getByRole("link", { name: "Delivery", exact: true }).click();
      await page.getByRole("tab", { name: "Work items" }).click();
      await page.getByRole("button", { name: "New work item" }).click();
      const request = page.getByRole("dialog", { name: "New work item" });
      await request.getByLabel("Target project").selectOption("");
      await request.getByLabel("Local workflow").fill("review");
      await request.getByLabel("Request", { exact: true }).fill("Review cart changes");
      await request.getByRole("button", { name: "Submit request" }).click();
      await expect(page.getByRole("button", { name: "Select api" })).toBeVisible();
      await page.getByRole("button", { name: "Select frontend" }).click();
      await page.getByRole("button", { name: "Review and start" }).click();
      const itemReview = page.getByRole("dialog", { name: "Review work item" });
      await expect(itemReview.getByText("frontend", { exact: true })).toBeVisible();
      await itemReview.getByRole("button", { name: "Cancel" }).click();
      await page.getByRole("link", { name: "Runs", exact: true }).click();
      await page.getByRole("button", { name: "New run" }).click();
      await expect(
        page.getByRole("heading", { name: "New run in frontend from main", exact: true }),
      ).toBeVisible();
      await expect(page.getByRole("list", { name: "Steps" }).getByText("review")).toBeVisible();
      await page.getByRole("button", { name: "Details", exact: true }).click();
      await expect(page.getByText("Repository", { exact: true })).toBeVisible();
      await page.getByRole("button", { name: "Start run", exact: true }).click();
      await expect(page).toHaveURL(/\/runs\/[0-9A-Z]+/, { timeout: 15_000 });
      const { evidence, reads } = runWindow(page);
      await reads("Details");
      const fact = (name: RegExp) => evidence.locator(".run-facts > div").filter({ hasText: name });
      await expect(fact(/^Project/)).toHaveText("Projectfrontend");
      await expect(fact(/^Workspace/)).toHaveText("Workspaceshop");
      expect(
        await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth),
      ).toBeLessThanOrEqual(1);
      expect(errors).toEqual([]);
    } finally {
      await stopLocalDaemon(daemon);
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  test("initializes an uninitialized repository inline from New run with zero hardcoded models and starts a run", async ({
    page,
  }) => {
    test.skip(
      !fs.existsSync(YUNTA_BIN) || !fs.existsSync(path.join(WEB_DIST, "index.html")),
      "Requires compiled yunta binary and built target/web-dist bundle",
    );

    const tmpRoot = makeShortTmpDir("yunta-uninit-");
    let daemon: DaemonHandle | null = null;
    try {
      const binDir = path.join(tmpRoot, "bin");
      const homeDir = path.join(tmpRoot, "home");
      const repoDir = path.join(tmpRoot, "repo");
      const sockPath = path.join(tmpRoot, "s.sock");
      const logPath = path.join(tmpRoot, "daemon.log");

      fs.mkdirSync(binDir, { recursive: true });
      const claudeStub = path.join(binDir, "claude");
      fs.writeFileSync(claudeStub, '#!/bin/sh\necho "claude 2.1.0"\n', { mode: 0o755 });

      initGitRepo(repoDir);
      fs.mkdirSync(path.join(repoDir, ".yunta/workflows"), { recursive: true });
      fs.writeFileSync(path.join(repoDir, "README.md"), "# Onboarding E2E\n");
      fs.writeFileSync(
        path.join(repoDir, ".yunta/workflows/onboarding-flow.yaml"),
        [
          "version: 1",
          "description: Guided onboarding test workflow",
          "defaults:",
          '  on_failure: { "*": ask }',
          "nodes:",
          "  confirm-start:",
          "    kind: gate",
          "    ask: always",
          "    message: Ready to proceed?",
          "    options:",
          "      - { id: approve, label: Approve }",
          "  implement:",
          "    kind: agent",
          "    after: [confirm-start]",
          "    runner: builder",
          "    permissions: read",
          "    network: none",
          '    prompt: "Summarize repository status."',
          "    outputs:",
          "      summary: text",
          "",
        ].join("\n"),
      );
      commitAll(repoDir, "initial commit without config");

      const started = await startLocalDaemon({
        repoDir,
        homeDir,
        sockPath,
        logPath,
        extraPathDir: binDir,
      });
      daemon = started.handle;
      expect(started.status.maintenance_reason ?? null).toBeNull();

      const openUrl = mintLocalOpenUrl(daemon);

      const consoleErrors: string[] = [];
      const pageErrors: string[] = [];
      page.on("console", (msg) => {
        if (msg.type() === "error") consoleErrors.push(msg.text());
      });
      page.on("pageerror", (err) => pageErrors.push(err.message));

      await page.goto(openUrl, { waitUntil: "networkidle" });
      expect(new URL(page.url()).searchParams.has("t")).toBe(false);

      await expect(page.getByRole("heading", { level: 1 })).toBeVisible({ timeout: 10_000 });
      await page.getByRole("button", { name: "Show terminal commands" }).click();
      await expect(page.getByText("yunta practice --dry-run", { exact: true })).toBeVisible();
      await page.getByRole("button", { name: /My repository/ }).click();
      await page.getByRole("button", { name: "Choose a workflow" }).click();

      const notice = page.getByRole("alert").filter({ hasText: "Detected providers" });
      await expect(notice.locator("dd").filter({ hasText: /\bclaude\b/ })).toBeVisible({
        timeout: 10_000,
      });
      // A press with something to settle first starts nothing and leads to it.
      const start = page.getByRole("button", { name: "Start run", exact: true });
      const initialize = page.getByRole("button", { name: "Initialize project config" });
      await start.click();
      await expect(initialize).toBeFocused();
      await expect(page).toHaveURL(/\/new$/);

      const overflowScreen = await page.evaluate(
        () => document.documentElement.scrollWidth - window.innerWidth,
      );
      expect(overflowScreen).toBeLessThanOrEqual(1);

      await initialize.click();

      // Verify `.yunta/config.yaml` was written on disk with zero hardcoded model IDs.
      const cfgPath = path.join(repoDir, ".yunta/config.yaml");
      await expect.poll(() => fs.existsSync(cfgPath), { timeout: 10_000 }).toBe(true);
      const writtenConfig = fs.readFileSync(cfgPath, "utf8");
      expect(writtenConfig).not.toMatch(/^\s*model:/m);
      expect(writtenConfig).not.toMatch(/claude-|gpt-|gemini-/i);

      await expect(page.getByText("Initialized .yunta/config.yaml.")).toBeVisible({
        timeout: 10_000,
      });
      await expect(initialize).toHaveCount(0);

      await start.click();
      await expect(page).toHaveURL(/\/runs\/[0-9A-Z]+/, { timeout: 15_000 });
      await expect(page.getByText("onboarding-flow").first()).toBeVisible({ timeout: 10_000 });
      await expect(runWindow(page).box.getByRole("heading")).toBeVisible({ timeout: 10_000 });

      const overflowRun = await page.evaluate(
        () => document.documentElement.scrollWidth - window.innerWidth,
      );
      expect(overflowRun).toBeLessThanOrEqual(1);

      expect(consoleErrors).toEqual([]);
      expect(pageErrors).toEqual([]);
    } finally {
      await stopLocalDaemon(daemon);
      fs.rmSync(tmpRoot, { recursive: true, force: true });
    }
  });

  test("recovers a post-7 drifted SQLite store from Maintenance Mode via /daemon 2-step confirmation without losing session", async ({
    page,
  }) => {
    test.skip(
      !fs.existsSync(YUNTA_BIN) || !fs.existsSync(path.join(WEB_DIST, "index.html")),
      "Requires compiled yunta binary and built target/web-dist bundle",
    );

    const tmpRoot = makeShortTmpDir("yunta-drift-");
    let daemon: DaemonHandle | null = null;
    try {
      const homeDir = path.join(tmpRoot, "home");
      const repoDir = path.join(tmpRoot, "repo");
      const sockPath = path.join(tmpRoot, "s.sock");
      const bootLogPath = path.join(tmpRoot, "boot.log");
      const maintLogPath = path.join(tmpRoot, "maint.log");

      initGitRepo(repoDir);
      fs.mkdirSync(path.join(repoDir, ".yunta"), { recursive: true });
      fs.writeFileSync(path.join(repoDir, ".yunta/config.yaml"), "project:\n  base: main\n");
      commitAll(repoDir, "initial commit");

      // 1. Boot daemon briefly to create a clean schema-7 database, then stop cleanly.
      const boot = await startLocalDaemon({
        repoDir,
        homeDir,
        sockPath,
        logPath: bootLogPath,
      });
      daemon = boot.handle;
      expect(boot.status.maintenance_reason ?? null).toBeNull();
      await stopLocalDaemon(daemon);
      daemon = null;

      // 2. Drop a non-indexed additive column to trigger post-7 SchemaDrift -> Maintenance Mode.
      const dbPath = path.join(homeDir, ".yunta/data/yunta.db");
      expect(fs.existsSync(dbPath)).toBe(true);
      execFileSync(
        "python3",
        [
          "-c",
          'import sqlite3, sys; c = sqlite3.connect(sys.argv[1]); c.execute("ALTER TABLE runs DROP COLUMN open_findings"); c.commit(); c.close()',
          dbPath,
        ],
        { stdio: "pipe" },
      );

      // 3. Restart isolated daemon -> boots into Maintenance Mode.
      const maint = await startLocalDaemon({
        repoDir,
        homeDir,
        sockPath,
        logPath: maintLogPath,
      });
      daemon = maint.handle;
      expect(typeof maint.status.maintenance_reason).toBe("string");
      expect(String(maint.status.maintenance_reason).length).toBeGreaterThan(0);

      const openUrl = mintLocalOpenUrl(daemon);

      const consoleErrors: string[] = [];
      const pageErrors: string[] = [];
      const unauthorizedResponses: string[] = [];
      page.on("console", (msg) => {
        if (msg.type() === "error") consoleErrors.push(msg.text());
      });
      page.on("pageerror", (err) => pageErrors.push(err.message));
      page.on("response", (resp) => {
        if (resp.status() === 401) {
          unauthorizedResponses.push(resp.url());
        }
      });

      await page.goto(openUrl, { waitUntil: "networkidle" });
      expect(new URL(page.url()).searchParams.has("t")).toBe(false);

      // Verify top-of-shell Maintenance Mode banner renders cleanly with zero overflow.
      await expect(page.getByText("Daemon is in Maintenance Mode")).toBeVisible({
        timeout: 10_000,
      });
      const overflowBanner = await page.evaluate(
        () => document.documentElement.scrollWidth - window.innerWidth,
      );
      expect(overflowBanner).toBeLessThanOrEqual(1);

      // Navigate to /daemon via the banner link.
      await page.getByRole("link", { name: "Open Migrations" }).first().click();
      await expect(page).toHaveURL(/\/daemon/, { timeout: 10_000 });
      await expect(page.getByRole("heading", { name: /storage & config migrations/i })).toBeVisible(
        { timeout: 10_000 },
      );
      await expect(page.getByText("blocking").first()).toBeVisible({ timeout: 10_000 });

      const overflowDaemon = await page.evaluate(
        () => document.documentElement.scrollWidth - window.innerWidth,
      );
      expect(overflowDaemon).toBeLessThanOrEqual(1);

      // Trigger 2-step confirmation and wait for arm lock.
      await page.getByRole("button", { name: "Apply blocking migrations" }).click();
      const confirmBtn = page.getByRole("button", {
        name: "Confirm apply blocking migrations",
      });
      await expect(confirmBtn).toBeVisible();
      await expect(confirmBtn).toBeDisabled();
      await expect(confirmBtn).toBeEnabled({ timeout: 3_000 });
      await confirmBtn.click();

      // Maintenance clears automatically and live workspace loads with session intact.
      await expect(page.getByText("Migrations applied and Maintenance Mode cleared.")).toBeVisible({
        timeout: 15_000,
      });
      await expect(page.getByText("Daemon is in Maintenance Mode")).toHaveCount(0, {
        timeout: 10_000,
      });

      // Navigate back to Inbox via in-app client routing (no full page reload) to prove
      // workspace invalidation cleared Maintenance Mode and restored live queries cleanly.
      await page.getByRole("link", { name: "Yunta" }).click();
      await expect(page).toHaveURL(/\/inbox/, { timeout: 10_000 });
      const inbox = page.getByRole("main");
      await expect(inbox.getByRole("heading", { level: 1, name: "Inbox" })).toBeVisible();
      await expect(inbox.getByRole("status")).toHaveText("Nothing needs your action", {
        timeout: 10_000,
      });
      await expect(inbox.getByRole("region", { name: "Getting started" })).toBeVisible();
      await expect(page.getByRole("heading", { name: "Sign in to continue" })).toHaveCount(0);

      const overflowInbox = await page.evaluate(
        () => document.documentElement.scrollWidth - window.innerWidth,
      );
      expect(overflowInbox).toBeLessThanOrEqual(1);

      expect(unauthorizedResponses).toEqual([]);
      expect(consoleErrors).toEqual([]);
      expect(pageErrors).toEqual([]);
    } finally {
      await stopLocalDaemon(daemon);
      fs.rmSync(tmpRoot, { recursive: true, force: true });
    }
  });
});
