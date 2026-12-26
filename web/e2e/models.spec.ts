// Exact models, from the pill to the run they start, against a real daemon whose CLIs are the
// protocol doubles.

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { test as base, expect, type Page } from "@playwright/test";
import {
  type DaemonHandle,
  initGitRepo,
  makeShortTmpDir,
  mintLocalOpenUrl,
  providerModels,
  startLocalDaemon,
  stopLocalDaemon,
  WEB_DIST,
  YUNTA_BIN,
} from "./daemon";
import { type Clis, HAS_DOUBLES, plantClis } from "./doubles";
import { newRunOf } from "./newRun";

const CONFIG = `# The runners of the team
project: { base: main }
runners:
  builder: { provider: claude, model: opus, effort: high }
  reviewer: { provider: codex, model: gpt-6.2-sol, effort: medium }
`;

const agent = (name: string, more = "") => `  ${name}:
    kind: agent
    permissions: read
    network: none
    prompt: Do ${name}
    outputs: { summary: text }
${more}`;

const WORKFLOWS = {
  tidy: agent("tidy"),
  build:
    agent("plan") +
    agent("implement", "    after: [plan]\n") +
    agent("review", "    after: [implement]\n    runner: reviewer\n"),
};

interface Yunta {
  /** Starts the daemon and opens the app on it. */
  start(clis?: Clis): Promise<void>;
  /** The address of a page of the app. */
  at(page: string): string;
  config(): string;
  workflow(name: string): string;
}

const test = base.extend<{ yunta: Yunta }>({
  yunta: async ({ page }, use, testInfo) => {
    const root = makeShortTmpDir("yunta-models-");
    const repoDir = path.join(root, "repo");
    const homeDir = path.join(root, "home");
    const yunta = path.join(repoDir, ".yunta");
    let daemon: DaemonHandle | null = null;
    const errors: string[] = [];
    page.on("pageerror", (error) => errors.push(error.message));
    try {
      initGitRepo(repoDir);
      fs.mkdirSync(path.join(yunta, "workflows"), { recursive: true });
      fs.writeFileSync(path.join(yunta, "config.yaml"), CONFIG);
      for (const [name, nodes] of Object.entries(WORKFLOWS)) {
        fs.writeFileSync(
          path.join(yunta, `workflows/${name}.yaml`),
          `version: 1\ndefaults:\n  runner: builder\n  on_failure: { "*": ask }\nnodes:\n${nodes}`,
        );
      }
      execFileSync("git", ["add", ".yunta"], { cwd: repoDir });
      execFileSync("git", ["commit", "-qm", "Set up Yunta"], { cwd: repoDir });
      await use({
        async start(clis) {
          const started = await startLocalDaemon({
            repoDir,
            homeDir,
            sockPath: path.join(root, "s.sock"),
            logPath: path.join(root, "daemon.log"),
            extraPathDir: plantClis(homeDir, clis),
          });
          daemon = started.handle;
          await page.goto(mintLocalOpenUrl(daemon), { waitUntil: "networkidle" });
        },
        at: (address) => new URL(address, page.url()).href,
        config: () => fs.readFileSync(path.join(yunta, "config.yaml"), "utf8"),
        workflow: (name) => fs.readFileSync(path.join(yunta, `workflows/${name}.yaml`), "utf8"),
      });
      expect(errors).toEqual([]);
    } finally {
      if (daemon && testInfo.status !== testInfo.expectedStatus) {
        // A page without lists looks the same whatever the reason. The daemon has it.
        await testInfo.attach("models", { body: providerModels(daemon) });
      }
      await stopLocalDaemon(daemon);
      fs.rmSync(root, { recursive: true, force: true });
    }
  },
});

test.skip(
  !HAS_DOUBLES || !fs.existsSync(YUNTA_BIN) || !fs.existsSync(path.join(WEB_DIST, "index.html")),
  "Requires the compiled daemon and doubles, and the web bundle",
);
test.setTimeout(90_000);
test.use({ actionTimeout: 10_000 });

const pill = (page: Page) => page.getByRole("button", { name: /^Model: / });
const model = (page: Page, name: string) =>
  page.getByRole("radiogroup", { name: "Model" }).getByRole("radio", { name });

const start = (page: Page) => page.getByRole("button", { name: "Start run", exact: true }).click();

/** Waits for the run on screen to finish, each step on the model of `ran`. */
async function finishedOn(page: Page, ran: Record<string, string>) {
  await expect(page).toHaveURL(/\/runs\/[0-9A-Z]+/, { timeout: 15_000 });
  await expect(page.getByText("finished", { exact: true }).first()).toBeVisible({
    timeout: 30_000,
  });
  await page.getByRole("tab", { name: "Steps" }).click();
  for (const [step, words] of Object.entries(ran)) {
    await expect(
      page.getByRole("tabpanel", { name: "Steps" }).getByRole("listitem").filter({ hasText: step }),
    ).toContainText(words);
  }
}

test("runs the exact model a person picks, from the pill to the run with the keyboard alone", async ({
  page,
  yunta,
}) => {
  await yunta.start();
  await newRunOf(page, "tidy");
  await expect(pill(page)).toHaveAccessibleName("Model: Opus 5.6, High effort, Claude Code");
  await pill(page).focus();
  await page.keyboard.press("Enter");
  await expect(model(page, "Opus 5.6")).toHaveAttribute("aria-checked", "true");
  await page.keyboard.press("/");
  await page.keyboard.type("haiku");
  await page.keyboard.press("Enter");
  await expect(page.getByRole("dialog")).toHaveCount(0);
  await expect(pill(page)).toHaveAccessibleName("Model: Haiku 5.5, High effort, Claude Code");
  await expect(pill(page)).toBeFocused();
  await page.keyboard.press("Tab");
  while (
    !(await page
      .getByRole("button", { name: "Start run", exact: true })
      .evaluate((start) => start === document.activeElement))
  ) {
    await page.keyboard.press("Tab");
  }
  await page.keyboard.press("Enter");
  await finishedOn(page, { tidy: "Haiku 5.5 · High" });
});

test("chooses the model of one step, and the others keep their runner's", async ({
  page,
  yunta,
}) => {
  await yunta.start();
  await newRunOf(page, "build");
  await expect(pill(page)).toHaveAccessibleName("Model: Opus 5.6 and 1 more");
  await pill(page).click();
  await page.getByRole("button", { name: /^review: / }).click();
  await model(page, "GPT 6.3 Astra").click();
  await page.getByRole("radio", { name: "Low", exact: true }).click();
  await page.getByRole("button", { name: "Back to every step" }).click();
  await expect(
    page.getByRole("button", { name: "review: GPT 6.3 Astra, Low effort, Codex, changed" }),
  ).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(pill(page)).toHaveAccessibleName("Model: Opus 5.6 and 1 more");
  await start(page);
  await finishedOn(page, {
    plan: "Opus 5.6 · High",
    implement: "Opus 5.6 · High",
    review: "GPT 6.3 Astra · Low",
  });
});

test("runs a model of another provider when the CLI of the runner is not here, for that run alone", async ({
  page,
  yunta,
}) => {
  await yunta.start({ codexAlone: true });
  await newRunOf(page, "tidy");
  const stops = page.getByRole("alert").filter({ hasText: "Claude Code" });
  await expect(stops).toBeVisible();
  await pill(page).click();
  await model(page, "GPT 6.3 Astra").click();
  await page.keyboard.press("Escape");
  await expect(pill(page)).toHaveAccessibleName(/^Model: GPT 6.3 Astra, .*Codex$/);
  await expect(stops).toHaveCount(0);
  await start(page);
  await finishedOn(page, { tidy: "GPT 6.3 Astra" });
  expect(yunta.config()).toBe(CONFIG);
  await newRunOf(page, "tidy");
  await expect(stops).toBeVisible();
});

test("keeps the model a person picked when its CLI goes on with another, and says who wrote what", async ({
  page,
  yunta,
}) => {
  await yunta.start({ flagged: "claude-opus-5-6" });
  await newRunOf(page, "tidy");
  await start(page);
  await finishedOn(page, { tidy: "Opus 5.6 then Haiku 5.5" });

  // A cell that gives its room away to the other columns breaks a name by its letters.
  await page.getByText("Token usage by session").click();
  const cell = page.getByRole("cell", { name: "Opus 5.6 then Haiku 5.5", exact: true });
  const lines = await cell.getByText("Haiku 5.5").evaluate((it) => {
    const words = document.createRange();
    words.selectNodeContents(it.lastChild ?? it);
    return words.getClientRects().length;
  });
  expect(lines).toBe(1);

  await page.getByRole("tab", { name: "Live" }).click();
  const answers = page.getByRole("tabpanel", { name: "Live" });
  await expect(answers).toContainText("tidy · Opus 5.6I read the request.");
  await expect(answers).toContainText("tidy · Haiku 5.5The summary is in.");
  const relay = answers.getByRole("button", {
    name: "Opus 5.6 then Haiku 5.5, flagged request",
  });
  await expect(relay).toHaveAttribute("aria-expanded", "false");
  await relay.click();
  await expect(answers).toContainText(
    "Opus 5.6 does not take requests flagged as unsafe. Claude Code chose Haiku 5.5. Choose who takes over",
  );
});

// The dashed line of a relay stands where the marks do, so what is read keeps clear of it.
test("leads from a change of model to who takes over the next time, and back to its place", async ({
  page,
  yunta,
}) => {
  await yunta.start({ flagged: "claude-opus-5-6" });
  await newRunOf(page, "tidy");
  await start(page);
  await finishedOn(page, { tidy: "Opus 5.6 then Haiku 5.5" });
  await page.getByRole("tab", { name: "Live" }).click();
  const relay = page.getByRole("button", { name: /^Opus 5.6 then Haiku 5.5/ });
  await relay.click();
  const { left } = await relay.evaluate((it) => it.getBoundingClientRect());
  for (const words of ["I read the request.", "The summary is in.", /^Opus 5.6 does not take/]) {
    const box = await page
      .getByRole("log")
      .getByText(words)
      .evaluate((it) => {
        const text = document.createRange();
        text.selectNodeContents(it);
        return text.getBoundingClientRect().left;
      });
    expect(box - left).toBeCloseTo(32, 0);
  }

  const choose = page.getByRole("link", { name: "Choose who takes over" });
  // A window whose first screen of Settings ends over the runners.
  await page.setViewportSize({ width: page.viewportSize()?.width ?? 0, height: 620 });
  await choose.click();
  const list = page.getByRole("dialog", { name: "If builder can't run" });
  await expect(list).toContainText(
    "The run stops and waits for you. On a flagged request, Claude Code goes on with a model it chooses.",
  );
  await expect(list.locator(":focus")).toHaveCount(1);
  await expect(page.locator(".runner-fallbacks button").first()).toBeInViewport();
  await list.getByRole("button", { name: "Another model" }).click();
  await list.getByRole("radio", { name: "GPT 6.3 Astra" }).click();
  await expect(list.getByRole("listitem")).toContainText("GPT 6.3 Astra · High");
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Save", exact: true }).click();
  await expect(page.getByText("Configuration saved.", { exact: true })).toBeVisible();
  expect(yunta.config()).toContain("codex/gpt-6.3-astra");

  await page.goBack();
  await expect(choose).toBeFocused();
  await expect(choose).toBeInViewport();
});

test("goes on with another model when the one in use runs out of quota", async ({
  page,
  yunta,
}) => {
  await yunta.start({ spent: "claude-opus-5-6" });
  await newRunOf(page, "build");
  await start(page);
  await page.getByRole("link", { name: "Review failure" }).click({ timeout: 30_000 });
  await expect(page.getByRole("heading", { name: "Claude Code ran out of quota" })).toHaveCount(1);
  await expect(
    page.getByRole("button", { name: "Continue with GPT 6.3 Astra, High effort, Codex" }),
  ).toBeVisible();
  await page.getByRole("button", { name: "Continue…" }).click();
  await page.getByRole("button", { name: "Sign Continue" }).click();
  await page.getByRole("link", { name: /^View run/ }).click();
  await finishedOn(page, {
    plan: "GPT 6.3 Astra · High",
    implement: "GPT 6.3 Astra · High",
    review: "GPT 6.2 Sol · Medium",
  });
});

test("goes on with another model of the same provider after a run was stopped", async ({
  page,
  yunta,
}) => {
  await yunta.start({ spent: "claude-opus-5-6" });
  await newRunOf(page, "tidy");
  await start(page);
  await page.getByRole("link", { name: "Review failure" }).click({ timeout: 30_000 });
  await page.getByRole("button", { name: /^\d+ *Stop/i }).click();
  await page.getByRole("button", { name: "Sign Stop" }).click();
  await page.getByRole("link", { name: /^View run/ }).click();
  await expect(page.getByText(/The tidy step was using Opus 5.6/)).toBeVisible();
  await page.getByRole("button", { name: /^Continue with / }).click();
  await model(page, "Haiku 5.5").click();
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Continue", exact: true }).click();
  await finishedOn(page, { tidy: "Haiku 5.5 · High" });
});

test("writes the rule of a runner, from the latest version to a fixed one and back", async ({
  page,
  yunta,
}) => {
  await yunta.start();
  await page.goto(yunta.at("/settings/project#runners"), { waitUntil: "networkidle" });
  const builder = page.getByRole("button", { name: /^Model for builder: / });
  const save = async () => {
    await page.keyboard.press("Escape");
    await page.getByRole("button", { name: "Save", exact: true }).click();
    await expect(page.getByText("Configuration saved.", { exact: true })).toBeVisible();
  };
  await expect(builder).toHaveAccessibleName(
    "Model for builder: Latest Opus · High, Claude Code. 5.6",
  );
  await builder.click();
  await page.getByRole("tab", { name: "Fixed version" }).click();
  await page.getByRole("button", { name: "1 older version" }).click();
  await model(page, "Opus 5.5").click();
  await save();
  expect(yunta.config()).toBe(CONFIG.replace("model: opus", 'model: "claude-opus-5-5"'));

  await page.reload({ waitUntil: "networkidle" });
  await expect(builder).toHaveAccessibleName(
    "Model for builder: Opus 5.5 · High, Claude Code. Opus 5.6 is out",
  );
  await builder.click();
  await page.getByRole("button", { name: "Follow the latest Opus" }).click();
  await save();
  expect(yunta.config()).toBe(CONFIG.replace("model: opus", 'model: "opus"'));
});

test("allows exact models in the organization, which every picker and rule keep to", async ({
  page,
  yunta,
}) => {
  await yunta.start();
  await page.goto(yunta.at("/settings/organization"), { waitUntil: "networkidle" });
  const of = (provider: string) => page.getByRole("group", { name: provider });
  await of("Claude Code").getByRole("radio", { name: "Some" }).check();
  await of("Claude Code").getByRole("checkbox", { name: "Opus 5.6" }).uncheck();
  await of("Codex").getByRole("radio", { name: "None" }).check();
  await page.getByRole("button", { name: /Save signed policy/ }).click();
  await page.getByRole("button", { name: "Sign & apply policy" }).click();
  await expect(page.getByText("Signed organization policy activated.")).toBeVisible();

  await page.reload({ waitUntil: "networkidle" });
  await expect(of("Codex").getByRole("radio", { name: "None" })).toBeChecked();
  for (const [name, isAllowed] of [
    ["Opus 5.6", false],
    ["Opus 5.5", true],
    ["Haiku 5.5", true],
  ] as const) {
    await expect(of("Claude Code").getByRole("checkbox", { name })).toBeChecked({
      checked: isAllowed,
    });
  }

  // The latest Opus is the newest one the organization allows.
  await newRunOf(page, "tidy");
  await expect(pill(page)).toHaveAccessibleName("Model: Opus 5.5, High effort, Claude Code");
  await pill(page).click();
  await expect(model(page, "Opus 5.6")).toHaveCount(0);
  await expect(page.getByText("1 not allowed by your organization")).toBeVisible();
  await page.getByRole("textbox", { name: "Search models" }).fill("5.6");
  await expect(model(page, "Opus 5.6")).toHaveAccessibleName(/Not allowed by your organization/);
  await page.keyboard.press("Escape");
  await start(page);
  await finishedOn(page, { tidy: "Opus 5.5 · High" });
});

test("gives a step another runner of the project in Studio", async ({ page, yunta }) => {
  await yunta.start();
  const before = yunta.workflow("build");
  await page.goto(yunta.at("/editor/build"), { waitUntil: "networkidle" });
  await page.getByLabel("Select node", { exact: true }).selectOption("review");
  await page.getByRole("button", { name: "Runner: reviewer, GPT 6.2 Sol · Medium, Codex" }).click();
  await page.getByRole("radio", { name: /^builder/ }).click();
  await expect(
    page.getByRole("button", { name: "Runner: builder, Opus 5.6 · High, Claude Code" }),
  ).toBeVisible();
  await page.getByRole("button", { name: "Save", exact: true }).click();
  await expect(page.getByText(/Saved build/)).toBeVisible();
  expect(yunta.workflow("build")).toBe(before.replace("runner: reviewer", "runner: builder"));
});

test("gives a workflow another default runner in Studio, and leaves the rest of its defaults", async ({
  page,
  yunta,
}) => {
  await yunta.start();
  const before = yunta.workflow("build");
  await page.goto(yunta.at("/editor/build"), { waitUntil: "networkidle" });
  await page
    .getByLabel("Select node", { exact: true })
    .selectOption({ label: "Workflow · 3 nodes" });
  await page
    .getByRole("button", { name: "Default runner: builder, Opus 5.6 · High, Claude Code" })
    .click();
  await page.getByRole("radio", { name: /^reviewer/ }).click();
  await expect(
    page.getByRole("button", { name: "Default runner: reviewer, GPT 6.2 Sol · Medium, Codex" }),
  ).toBeVisible();
  await page.getByRole("button", { name: "Save", exact: true }).click();
  await expect(page.getByText(/Saved build/)).toBeVisible();
  expect(yunta.workflow("build")).toBe(before.replace("  runner: builder", "  runner: reviewer"));
});
