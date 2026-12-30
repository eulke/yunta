import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { AxeBuilder } from "@axe-core/playwright";
import { test as base, expect, type Page } from "@playwright/test";
import { capture } from "./capture";
import {
  buildIsolatedEnv,
  initGitRepo,
  makeShortTmpDir,
  mintLocalOpenUrl,
  startLocalDaemon,
  stopLocalDaemon,
  WEB_DIST,
  YUNTA_BIN,
} from "./daemon";

const source = `# Preserve this comment
version: 1
description: Delivery
defaults:
  on_failure: { "*": ask }
nodes:
  unit:
    kind: command
    script: echo current
  review:
    kind: gate
    ask: always
    after: [unit]
    options:
      - { id: release, label: Release }
      - { id: revise, label: Revise, to: unit, max: 2 }
  confirm:
    kind: gate
    ask: always
    after: [review]
    options: [{ id: done, label: Done }]
  check:
    kind: command
    script: echo check
`;

const test = base.extend<{ studio: { file: string; url: string; check: () => void } }>({
  studio: async ({ page }, use) => {
    test.skip(
      !fs.existsSync(YUNTA_BIN) || !fs.existsSync(path.join(WEB_DIST, "index.html")),
      "Requires the daemon and packaged Web app",
    );
    const root = makeShortTmpDir("yunta-studio-");
    const repoDir = path.join(root, "repo");
    const file = path.join(repoDir, ".yunta/workflows/delivery.yaml");
    initGitRepo(repoDir);
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(path.join(repoDir, ".yunta/config.yaml"), "project:\n  base: main\n");
    fs.writeFileSync(file, source);
    const { handle } = await startLocalDaemon({
      repoDir,
      homeDir: path.join(root, "home"),
      sockPath: path.join(root, "s.sock"),
      logPath: path.join(root, "daemon.log"),
    });
    try {
      await page.goto(mintLocalOpenUrl(handle), { waitUntil: "networkidle" });
      await use({
        file,
        check: () =>
          execFileSync(YUNTA_BIN, ["--socket", handle.sockPath, "check", "delivery"], {
            cwd: repoDir,
            env: buildIsolatedEnv(handle),
          }),
        url: new URL("/editor/delivery", page.url()).href,
      });
    } finally {
      await stopLocalDaemon(handle);
      fs.rmSync(root, { recursive: true, force: true });
    }
  },
});

const choose = (page: Page, id: string) =>
  page.getByLabel("Select node", { exact: true }).selectOption(id);
const button = (page: Page, name: string) => page.getByRole("button", { name, exact: true });
const tab = (page: Page, name: string) => page.getByRole("tab", { name });
const yaml = (page: Page) => page.getByRole("region", { name: "Workflow YAML editor" });

test("protects pending changes through rename, undo, save and reopen", async ({ page, studio }) => {
  await page.goto(studio.url);
  await choose(page, "unit");
  const script = page.getByLabel("Script", { exact: true });
  const id = page.getByLabel("Node ID", { exact: true });
  await script.fill("echo next");
  await id.fill("changed");
  await button(page, "Rename").click();
  await expect(page.getByText(/Apply or cancel Script/)).toBeVisible();
  await choose(page, "review");
  await expect(script).toHaveValue("echo next");
  await expect(id).toHaveValue("changed");
  await expect(button(page, "Save")).toBeDisabled();
  await capture(page, "studio-pending");
  await button(page, "Apply").click();
  await button(page, "Rename").click();
  await expect(page.getByLabel("Select node", { exact: true })).toHaveValue("changed");
  await button(page, "Undo").click();
  await expect(id).toHaveValue("unit");
  await expect(script).toHaveValue("echo next");
  await button(page, "Redo").click();
  await tab(page, "YAML").click();
  await expect(yaml(page)).toContainText("after: [changed]");
  await button(page, "Save").click();
  await expect(page.getByText(/Saved delivery/)).toBeVisible();
  expect(fs.readFileSync(studio.file, "utf8")).toContain("# Preserve this comment");
  studio.check();
  await page.reload();
  await choose(page, "changed");
  await expect(script).toHaveValue("echo next");
  await expect(
    page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth),
  ).resolves.toBeLessThanOrEqual(1);
});

test("prevents a cycle in either direction and restores every connection", async ({
  page,
  studio,
}) => {
  await page.goto(studio.url);
  await choose(page, "unit");
  const edges = page.locator(".react-flow__edge");
  await expect(edges).toHaveCount(3);
  await button(page, "Focus connections").click();
  await expect(edges).toHaveCount(2);
  await button(page, "Focus connections").click();
  await expect(edges).toHaveCount(3);
  await expect(button(page, "Undo")).toBeDisabled();
  await page.getByLabel("Add upstream node").selectOption("confirm");
  await expect(page.getByText(/confirm → unit → review → confirm/)).toBeVisible();
  await expect(button(page, "Connect")).toBeDisabled();
  await choose(page, "confirm");
  await button(page, "Runs before").click();
  await page.getByLabel("Add downstream node").selectOption("unit");
  await expect(button(page, "Connect")).toBeDisabled();
  await page.getByLabel("Add downstream node").selectOption("check");
  await button(page, "Connect").press("Enter");
  await expect(button(page, "Disconnect check")).toBeVisible();
  await expect
    .poll(async () => {
      const canvas = await page.locator(".react-flow").boundingBox();
      if (!canvas) return false;
      for (const id of ["check", "confirm"]) {
        const box = await page.locator(`.react-flow__node[data-id="${id}"]`).boundingBox();
        if (
          !box ||
          box.x < canvas.x - 1 ||
          box.x + box.width > canvas.x + canvas.width + 1 ||
          box.y < canvas.y - 1 ||
          box.y + box.height > canvas.y + canvas.height + 1
        )
          return false;
      }
      return true;
    })
    .toBe(true);
  await capture(page, "studio-connection");
  await button(page, "Disconnect check").press("Enter");
  await expect(edges).toHaveCount(3);
});

test("keeps the catalog source available while its map loads", async ({ page, studio }) => {
  const download = Promise.withResolvers<void>();
  await page.route("**/WorkflowCanvas-*.js", async (route) => {
    await download.promise;
    await route.continue();
  });
  try {
    await page.goto(new URL("/editor", studio.url).href, { waitUntil: "domcontentloaded" });
    await expect(button(page, "YAML")).toBeVisible();
    await button(page, "YAML").click();
    await expect(page.getByRole("textbox", { name: "Workflow source" })).toHaveValue(source);
  } finally {
    download.resolve();
  }
  await button(page, "Map").click();
  await expect(page.locator(".react-flow__node")).toHaveCount(4);
});

test("retains the YAML draft when the WebAssembly download fails and retries", async ({
  page,
  studio,
}) => {
  await page.route("**/*.wasm", (route) => route.abort());
  await page.goto(studio.url);
  await expect(page.getByText(/Workflow engine unavailable/)).toBeVisible();
  await expect(yaml(page)).toContainText("echo current");
  await page.locator(".cm-content").click();
  await page.keyboard.press("ControlOrMeta+Home");
  await page.keyboard.insertText("# draft\n");
  await page.unroute("**/*.wasm");
  await button(page, "Retry").click();
  await expect(page.locator(".react-flow__node")).toHaveCount(4);
  await expect(yaml(page)).toContainText("# draft");
  await tab(page, "Properties").click();
  await choose(page, "unit");
  await expect(page.getByLabel("Script", { exact: true })).toHaveValue("echo current");
});

test("edits a gate option and a failure rule without replacing other entries", async ({
  page,
  studio,
}) => {
  await page.goto(studio.url);
  await expect(page.getByLabel("Select node", { exact: true })).toHaveValue("review");
  await button(page, "Edit option revise").click();
  const id = page.getByLabel("Option ID", { exact: true });
  await id.fill("release");
  await button(page, "Apply").click();
  await expect(page.getByText(/already exists/)).toBeVisible();
  await id.fill("retry");
  await page.getByLabel("Label", { exact: true }).fill("Repeat test");
  await page.getByLabel("Max rounds", { exact: true }).fill("3");
  await button(page, "Apply").click();
  await expect(button(page, "Edit option retry")).toContainText("Repeat test");
  await button(page, "Undo").click();
  await expect(button(page, "Edit option revise")).toBeVisible();
  await button(page, "Redo").click();
  await button(page, "Add failure route").click();
  await page.getByLabel("Failure key").fill("*");
  await page.getByLabel("Failure action").selectOption("retry");
  await page.getByLabel("Limit", { exact: true }).fill("2");
  await button(page, "Apply route").click();
  await button(page, "Add failure route").click();
  await page.getByLabel("Failure key").fill("*");
  await page.getByLabel("Failure action").selectOption("ask");
  await button(page, "Apply route").click();
  await expect(page.getByText(/already exists/)).toBeVisible();
  await button(page, "Cancel").click();
  await expect(button(page, "Edit route *")).toContainText("Retry 2");
  await button(page, "Edit route *").click();
  await page.getByLabel("Failure action").selectOption("ask");
  await button(page, "Replace route").click();
  await tab(page, "YAML").click();
  await expect(yaml(page)).toContainText("id: retry");
  await expect(yaml(page)).toContainText("max: 3");
  await button(page, "Save").click();
  await expect(page.getByText(/Saved delivery/)).toBeVisible();
  studio.check();
  await page.reload();
  await choose(page, "review");
  await expect(button(page, "Edit route *")).toContainText("Ask");
  await expect(button(page, "Edit option retry")).toContainText("Repeat test");
});

test("checks keyboard navigation and the inspector after a hidden resize", async ({
  page,
  studio,
}) => {
  await page.goto(studio.url);
  await choose(page, "unit");
  const graph = page.locator(".react-flow");
  await graph.evaluate((el) => {
    if (el.parentElement) el.parentElement.hidden = true;
  });
  await page.setViewportSize({ width: 728, height: 840 });
  await graph.evaluate((el) => {
    if (el.parentElement) el.parentElement.hidden = false;
  });
  await expect(graph).toBeVisible();
  await page.getByRole("button", { name: "Jump to properties" }).press("Enter");
  await expect(tab(page, "Properties")).toBeFocused();
  await page.keyboard.press("ArrowRight");
  await expect(tab(page, "YAML")).toHaveAttribute("aria-selected", "true");
  await page.keyboard.press("ArrowLeft");
  await expect(tab(page, "Properties")).toHaveAttribute("aria-selected", "true");
  const result = await new AxeBuilder({ page })
    .include("main")
    .withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"])
    .analyze();
  expect(
    result.violations.map((v) => [
      v.id,
      v.nodes.map((n) => [n.target, n.failureSummary]).slice(0, 3),
    ]),
  ).toEqual([]);
});

test("edits the six kinds through their actual properties", async ({ page, studio }) => {
  fs.appendFileSync(
    studio.file,
    `  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  implement: {kind: tasks, plan: nodes.plan.tasks, concurrency: 1}
  publish: {kind: pull_request, title: Review}
  child: {kind: call, workflow: child}
`,
  );
  await page.goto(studio.url);
  const add = async (key: string) =>
    page.getByRole("combobox", { name: "Add property" }).selectOption(key);
  await choose(page, "unit");
  await add("run");
  await page.getByLabel("Command", { exact: true }).fill("test");
  await button(page, "Add property").click();
  await expect(page.getByLabel("Script", { exact: true })).toHaveCount(0);
  await button(page, "Undo").click();
  await expect(page.getByLabel("Script", { exact: true })).toHaveValue("echo current");
  await choose(page, "review");
  await add("timeout");
  await page.getByLabel("Timeout", { exact: true }).fill("10m");
  await button(page, "Add property").click();
  await button(page, "Remove Timeout").click();
  await choose(page, "plan");
  await page.getByLabel("Prompt", { exact: true }).fill("{file: prompts/design.md}");
  await button(page, "Apply").click();
  await choose(page, "implement");
  await page.getByLabel("Concurrency", { exact: true }).fill("2");
  await button(page, "Apply").click();
  await choose(page, "publish");
  await add("draft");
  await page.getByLabel("Draft", { exact: true }).selectOption("true");
  await button(page, "Add property").click();
  await choose(page, "child");
  await add("inputs");
  await page.getByLabel("Inputs", { exact: true }).fill("{topic: example}");
  await button(page, "Add property").click();
  await tab(page, "YAML").click();
  for (const text of ["prompts/design.md", "concurrency: 2", "draft: true", "topic: example"]) {
    await expect(yaml(page)).toContainText(text);
  }
});

test("reroutes a gate from its canvas port and preserves the limit", async ({ page, studio }) => {
  test.skip(
    test.info().project.name !== "chromium-desktop",
    "Pointer drag uses the desktop canvas",
  );
  fs.writeFileSync(
    studio.file,
    source.replace("script: echo check", "standby: true\n    script: echo check"),
  );
  await page.goto(studio.url);
  const handle = page.locator('[data-id="review"] [data-handleid="opt:revise"]');
  const target = page.locator('[data-id="check"] .react-flow__handle.target');
  await expect(handle).toBeVisible({ timeout: 15_000 });
  await handle.dragTo(target);
  await tab(page, "YAML").click();
  await expect(yaml(page)).toContainText("to: check, max: 2");
  await button(page, "Save").click();
  await expect(page.getByText(/Saved delivery/)).toBeVisible();
  expect(fs.readFileSync(studio.file, "utf8")).toContain("to: check, max: 2");
  studio.check();
});

test("keeps the first node choice as soon as the graph is available", async ({ page, studio }) => {
  // Select on the first DOM update with options, before a later frame can hide a selection race.
  await page.addInitScript(() => {
    const observer = new MutationObserver(() => {
      const menu = document.querySelector<HTMLSelectElement>('select[aria-label="Select node"]');
      if (!menu?.querySelector('option[value="unit"]')) return;
      observer.disconnect();
      menu.value = "unit";
      menu.dispatchEvent(new Event("input", { bubbles: true }));
      menu.dispatchEvent(new Event("change", { bubbles: true }));
    });
    observer.observe(document, { childList: true, subtree: true });
  });
  await page.goto(studio.url);
  await expect(page.getByText("Valid", { exact: true })).toBeVisible();
  await expect(page.getByLabel("Select node", { exact: true })).toHaveValue("unit");
  await expect(page.getByLabel("Script", { exact: true })).toHaveValue("echo current");
});

test("keeps the workflow overview when a delayed lookup finds no matching run", async ({
  page,
  studio,
}) => {
  const runs = Promise.withResolvers<void>();
  await page.route("**/rpc", async (route) => {
    if (route.request().postDataJSON().method === "run.list") await runs.promise;
    await route.continue();
  });
  try {
    await page.goto(`${studio.url}?run=missing`);
    await tab(page, "Trace").click();
    await expect(page.getByLabel("Loading runs")).toBeVisible();
    await page.locator(".react-flow__pane").click({ position: { x: 8, y: 8 } });
  } finally {
    runs.resolve();
  }
  await expect(page.getByText(/This run is unavailable/)).toBeVisible();
  await expect(page.getByLabel("Select node", { exact: true })).toHaveValue("");
});

test("recovers an edited script after another writer saves", async ({ page, studio }) => {
  await page.goto(studio.url);
  await choose(page, "unit");
  await page.getByLabel("Script", { exact: true }).fill("echo local");
  await button(page, "Apply").click();
  fs.writeFileSync(studio.file, source.replace("echo current", "echo disk"));
  await button(page, "Save").click();
  await expect(page.getByText(/Workflow changed on disk/)).toBeVisible();
  await expect(page.getByLabel("Script", { exact: true })).toHaveValue("echo local");
  await expect(button(page, "Save")).toBeDisabled();
  await button(page, "Overwrite with my YAML…").click();
  await button(page, "Cancel").click();
  expect(fs.readFileSync(studio.file, "utf8")).toContain("echo disk");
  await tab(page, "YAML").click();
  await expect(yaml(page)).toContainText("echo local");
  const downloaded = page.waitForEvent("download");
  await button(page, "Download YAML").click();
  const file = await downloaded;
  expect(file.suggestedFilename()).toBe("delivery.yaml");
  expect(fs.readFileSync(await file.path(), "utf8")).toContain("echo local");
  expect(fs.readFileSync(studio.file, "utf8")).toContain("echo disk");
});

for (const count of [14, 60]) {
  test(`focus keeps all ${count} node positions and restores edges`, async ({ page, studio }) => {
    test.skip(
      test.info().project.name !== "chromium-desktop",
      "Layout is independent of client size",
    );
    const extra = Array.from(
      { length: count - 4 },
      (_, index) =>
        `  job-${index}: {kind: command, script: echo work, after: [${index === 0 ? "check" : `job-${index - 1}`}]}\n`,
    ).join("");
    fs.appendFileSync(studio.file, extra);
    await page.goto(studio.url);
    await choose(page, "job-4");
    const nodes = page.locator(".react-flow__node");
    const edges = page.locator(".react-flow__edge");
    await expect(nodes).toHaveCount(count);
    await expect(edges).toHaveCount(count - 1);
    const positions = () =>
      nodes.evaluateAll((ns) => ns.map((n) => (n as HTMLElement).style.transform));
    const original = await positions();
    await button(page, "Focus connections").click();
    await expect(edges).toHaveCount(2);
    expect(await positions()).toEqual(original);
    await button(page, "Focus connections").click();
    await expect(edges).toHaveCount(count - 1);
    expect(await positions()).toEqual(original);
    await expect(button(page, "Undo")).toBeDisabled();
    expect(fs.readFileSync(studio.file, "utf8")).toEqual(source + extra);
  });
}
