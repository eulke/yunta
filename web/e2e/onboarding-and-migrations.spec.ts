import { type ChildProcess, execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { expect, test } from "@playwright/test";

const YUNTA_BIN =
  process.env.YUNTA_BIN ??
  process.env.YUNTA_E2E_BIN ??
  path.resolve(process.cwd(), "../target/debug/yunta");
const WEB_DIST = process.env.YUNTA_WEB_DIST ?? path.resolve(process.cwd(), "../target/web-dist");

interface DaemonHandle {
  child: ChildProcess;
  logPath: string;
  repoDir: string;
  homeDir: string;
  sockPath: string;
  extraPathDir?: string;
}

function makeShortTmpDir(prefix: string): string {
  // Prefer `/tmp` when present so Unix domain socket paths stay well below macOS's 104-byte limit.
  const base = fs.existsSync("/tmp") ? "/tmp" : os.tmpdir();
  return fs.mkdtempSync(path.join(base, prefix));
}

function buildIsolatedEnv(opts: {
  homeDir: string;
  sockPath: string;
  extraPathDir?: string;
  noBrowser?: boolean;
}): NodeJS.ProcessEnv {
  const cleanEnv: NodeJS.ProcessEnv = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("YUNTA_")) {
      cleanEnv[key] = value;
    }
  }
  const pathVal = opts.extraPathDir
    ? `${opts.extraPathDir}${path.delimiter}${cleanEnv.PATH ?? ""}`
    : cleanEnv.PATH;
  return {
    ...cleanEnv,
    HOME: opts.homeDir,
    YUNTA_SOCKET: opts.sockPath,
    YUNTA_WEB_DIST: WEB_DIST,
    ...(pathVal ? { PATH: pathVal } : {}),
    ...(opts.noBrowser ? { YUNTA_NO_BROWSER: "1" } : {}),
  };
}

function initGitRepo(repoDir: string): void {
  fs.mkdirSync(repoDir, { recursive: true });
  execFileSync("git", ["init", "-q", "-b", "main"], { cwd: repoDir, stdio: "pipe" });
  execFileSync("git", ["config", "user.email", "e2e@yunta.local"], {
    cwd: repoDir,
    stdio: "pipe",
  });
  execFileSync("git", ["config", "user.name", "Yunta E2E"], {
    cwd: repoDir,
    stdio: "pipe",
  });
}

function commitAll(repoDir: string, message: string): void {
  execFileSync("git", ["add", "-A"], { cwd: repoDir, stdio: "pipe" });
  execFileSync("git", ["commit", "-q", "-m", message], { cwd: repoDir, stdio: "pipe" });
}

async function startLocalDaemon(opts: {
  repoDir: string;
  homeDir: string;
  sockPath: string;
  logPath: string;
  extraPathDir?: string;
}): Promise<{ handle: DaemonHandle; status: Record<string, unknown> }> {
  fs.mkdirSync(opts.homeDir, { recursive: true });
  const logFd = fs.openSync(opts.logPath, "w");
  const child = spawn(YUNTA_BIN, ["daemon", "start", "--socket", opts.sockPath], {
    cwd: opts.repoDir,
    env: buildIsolatedEnv(opts),
    stdio: ["ignore", logFd, logFd],
  });
  fs.closeSync(logFd);

  let exitedCode: number | null = null;
  let exitedSignal: NodeJS.Signals | null = null;
  child.once("exit", (code, signal) => {
    exitedCode = code;
    exitedSignal = signal;
  });

  const handle: DaemonHandle = {
    child,
    logPath: opts.logPath,
    repoDir: opts.repoDir,
    homeDir: opts.homeDir,
    sockPath: opts.sockPath,
    ...(opts.extraPathDir ? { extraPathDir: opts.extraPathDir } : {}),
  };

  const deadline = Date.now() + 20_000;
  while (Date.now() < deadline) {
    if (exitedCode !== null || exitedSignal !== null) {
      const log = fs.existsSync(opts.logPath) ? fs.readFileSync(opts.logPath, "utf8") : "";
      throw new Error(
        `yunta daemon exited early (code=${exitedCode}, signal=${exitedSignal}):\n${log}`,
      );
    }
    if (fs.existsSync(opts.sockPath)) {
      try {
        const out = execFileSync(
          YUNTA_BIN,
          ["--socket", opts.sockPath, "--json", "daemon", "status"],
          {
            cwd: opts.repoDir,
            env: buildIsolatedEnv(opts),
            stdio: "pipe",
            encoding: "utf8",
          },
        );
        const status = JSON.parse(out) as Record<string, unknown>;
        return { handle, status };
      } catch {
        // Socket exists but daemon is still finishing bind/startup.
      }
    }
    await new Promise((r) => setTimeout(r, 100));
  }

  await stopLocalDaemon(handle);
  const log = fs.existsSync(opts.logPath) ? fs.readFileSync(opts.logPath, "utf8") : "";
  throw new Error(`Timed out waiting for yunta daemon on ${opts.sockPath}:\n${log}`);
}

async function waitForExit(child: ChildProcess, timeoutMs: number): Promise<boolean> {
  if (child.exitCode !== null || child.signalCode !== null) {
    return true;
  }
  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      child.off("exit", onExit);
      resolve(false);
    }, timeoutMs);
    const onExit = () => {
      clearTimeout(timer);
      resolve(true);
    };
    child.once("exit", onExit);
  });
}

async function stopLocalDaemon(handle: DaemonHandle | null): Promise<void> {
  if (!handle) return;
  if (handle.child.exitCode === null && handle.child.signalCode === null) {
    try {
      execFileSync(YUNTA_BIN, ["--socket", handle.sockPath, "daemon", "stop"], {
        cwd: handle.repoDir,
        env: buildIsolatedEnv(handle),
        stdio: "pipe",
        timeout: 5_000,
      });
    } catch {
      // Fall through to signal termination.
    }
    const stoppedCleanly = await waitForExit(handle.child, 5_000);
    if (!stoppedCleanly) {
      handle.child.kill("SIGTERM");
      const stoppedTerm = await waitForExit(handle.child, 3_000);
      if (!stoppedTerm) {
        handle.child.kill("SIGKILL");
        await waitForExit(handle.child, 2_000);
      }
    }
  }
}

function mintLocalOpenUrl(handle: DaemonHandle): string {
  const out = execFileSync(YUNTA_BIN, ["--socket", handle.sockPath, "--json", "open"], {
    cwd: handle.repoDir,
    env: buildIsolatedEnv({
      homeDir: handle.homeDir,
      sockPath: handle.sockPath,
      ...(handle.extraPathDir ? { extraPathDir: handle.extraPathDir } : {}),
      noBrowser: true,
    }),
    stdio: "pipe",
    encoding: "utf8",
  });
  const parsed = JSON.parse(out) as { web_url?: string };
  if (!parsed.web_url) {
    throw new Error(`yunta --json open did not return web_url: ${out}`);
  }
  return parsed.web_url;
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
      const errors: string[] = [];
      page.on("pageerror", (error) => errors.push(error.message));
      await page.goto(mintLocalOpenUrl(daemon));
      await page.getByRole("button", { name: "Workspaces", exact: true }).click();
      await page.getByRole("button", { name: "New workspace" }).click();
      const editor = page.getByRole("dialog", { name: "New workspace" });
      await editor.getByLabel("Name", { exact: true }).fill("Shop");
      await editor.getByRole("checkbox", { name: "api" }).check();
      await editor.getByRole("checkbox", { name: "frontend" }).check();
      await editor.getByRole("button", { name: "Create workspace" }).click();
      await page.getByRole("button", { name: "Open api in Shop" }).click();
      const project = page.getByLabel("Active project");
      await expect(project).toHaveValue("api");
      await expect(project.locator("option")).toHaveText(["api", "frontend"]);
      await project.selectOption("frontend");
      await page.reload();
      await expect(page.getByRole("button", { name: "Workspaces, active Shop" })).toBeVisible();
      await expect(project).toHaveValue("frontend");
      await page.getByRole("link", { name: "Work", exact: true }).click();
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
      await page.getByRole("tab", { name: "Runs", exact: true }).click();
      await page.getByRole("button", { name: "Start run" }).click();
      const review = page.getByRole("dialog", { name: "Start a run" });
      await expect(review.getByText("frontend", { exact: true })).toBeVisible();
      await expect(review.getByText("shop", { exact: true })).toBeVisible();
      await expect(review.getByText(/Writable paths/)).toBeVisible();
      await review.getByRole("button", { name: "Start run" }).click();
      await expect(page).toHaveURL(/\/runs\/[0-9A-Z]+/, { timeout: 15_000 });
      await expect(page.getByRole("main").getByText("frontend", { exact: true })).toBeVisible();
      await expect(page.getByRole("main").getByText("shop", { exact: true })).toBeVisible();
      expect(
        await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth),
      ).toBeLessThanOrEqual(1);
      expect(errors).toEqual([]);
    } finally {
      await stopLocalDaemon(daemon);
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  test("initializes an uninitialized repository inline from Start Run with zero hardcoded models and starts a run", async ({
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
      await page.getByRole("button", { name: "Start run" }).first().click();

      const dialog = page.getByRole("dialog", { name: "Start a run" });
      await expect(dialog).toBeVisible();
      await expect(dialog.getByText("Project setup required")).toBeVisible({ timeout: 10_000 });
      await expect(
        dialog
          .locator("dd")
          .filter({ hasText: /\bclaude\b/ })
          .first(),
      ).toBeVisible({
        timeout: 10_000,
      });

      const submitBtn = dialog.getByRole("button", { name: "Start run" });
      await expect(submitBtn).toBeDisabled();

      const overflowDialog = await page.evaluate(
        () => document.documentElement.scrollWidth - window.innerWidth,
      );
      expect(overflowDialog).toBeLessThanOrEqual(1);

      await dialog.getByRole("button", { name: "Initialize project config" }).click();

      // Verify `.yunta/config.yaml` was written on disk with zero hardcoded model IDs.
      const cfgPath = path.join(repoDir, ".yunta/config.yaml");
      await expect.poll(() => fs.existsSync(cfgPath), { timeout: 10_000 }).toBe(true);
      const writtenConfig = fs.readFileSync(cfgPath, "utf8");
      expect(writtenConfig).not.toMatch(/^\s*model:/m);
      expect(writtenConfig).not.toMatch(/claude-|gpt-|gemini-/i);

      await expect(dialog.getByText("Status: ready for inputs")).toBeVisible({ timeout: 10_000 });
      await expect(dialog.getByText(/no providers available/i)).toHaveCount(0);
      await expect(submitBtn).toBeEnabled({ timeout: 10_000 });

      await submitBtn.click();
      await expect(page).toHaveURL(/\/runs\/[0-9A-Z]+/, { timeout: 15_000 });
      await expect(page.getByText("onboarding-flow").first()).toBeVisible({ timeout: 10_000 });
      await expect(page.getByRole("link", { name: "Open waiting decision" })).toBeVisible({
        timeout: 10_000,
      });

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

      // Navigate back to Today via in-app client routing (no full page reload) to prove
      // workspace invalidation cleared Maintenance Mode and restored live queries cleanly.
      await page.getByRole("link", { name: "Yunta" }).click();
      await expect(page).toHaveURL(/\/today/, { timeout: 10_000 });
      await expect(page.getByRole("heading", { level: 1, name: /all caught up/i })).toBeVisible({
        timeout: 10_000,
      });
      await expect(page.getByRole("heading", { name: "Sign in to continue" })).toHaveCount(0);

      const overflowToday = await page.evaluate(
        () => document.documentElement.scrollWidth - window.innerWidth,
      );
      expect(overflowToday).toBeLessThanOrEqual(1);

      expect(unauthorizedResponses).toEqual([]);
      expect(consoleErrors).toEqual([]);
      expect(pageErrors).toEqual([]);
    } finally {
      await stopLocalDaemon(daemon);
      fs.rmSync(tmpRoot, { recursive: true, force: true });
    }
  });
});
