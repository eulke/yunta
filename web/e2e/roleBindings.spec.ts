import path from "node:path";
import { expect, type Page } from "@playwright/test";
import type { Event as RunEvent } from "../src/protocol/generated";
import { rpc } from "./connectorHost";
import { newRunOf } from "./newRun";
import { agent, testOver } from "./ownDaemon";
import { accessible, overflowOf } from "./runWindow";
import { settingsTopic } from "./settingsTopics";

const source = `version: 1
defaults:
  role: reviewer
  roles:
    reviewer: { cli: codex, model: gpt-6.2-sol, effort: medium }
  on_failure: { "*": ask }
nodes:
${agent("inspect")}`;

const test = testOver({
  config: `project: { base: main }
agent_profiles:
  reviewer: {provider: claude, model: haiku}
  team: {provider: claude, model: opus, effort: high}
`,
  workflows: {},
  files: { ".yunta/workflows/check.yaml": source },
});

async function capture(page: Page, project: string, name: string) {
  expect(await overflowOf(page)).toBeLessThanOrEqual(1);
  const dir = process.env.YUNTA_E2E_SCREENSHOT_DIR;
  if (dir)
    await page.screenshot({
      path: path.join(dir, `${project}-roles-${name}.png`),
      animations: "disabled",
      scale: "css",
    });
}

async function save(page: Page, name = "Save") {
  await page.getByRole("button", { name, exact: true }).click();
  await expect(page.getByText("Configuration saved.", { exact: true })).toBeVisible();
}

test("a portable default runs in place of the same-name profile and keeps its role in the record", async ({
  page,
  yunta,
}, info) => {
  test.setTimeout(90000);
  await yunta.start();
  await newRunOf(page, "check");
  const preview = page.getByRole("list", { name: "Workflow roles" });
  await expect(preview).toContainText(/reviewer.*workflow default.*GPT 6.2 Sol/i);
  await expect(page.locator("main")).not.toContainText("workflow-role-");
  await capture(page, info.project.name, "workflow-default");
  await page.getByRole("button", { name: "Start run", exact: true }).click();
  await expect(page).toHaveURL(/\/runs\/[0-9A-Z]+/);
  await expect(page.locator(".run-head .run-status")).toHaveText(/^Finished/i, { timeout: 30000 });
  await expect(page.locator("main")).not.toContainText("workflow-role-");
  const run = new URL(page.url()).pathname.split("/")[2] ?? "";
  // The CLI keeps replay keys. Ordinary views use the role people recognize.
  const { items }: { items: RunEvent[] } = JSON.parse(yunta.events(run));
  const events = items.map(({ body }) => body);
  const created = events.find((body) => body.kind === "run_created");
  const key = created?.config.role_plan?.workflow?.reviewer;
  expect(key).toBeTruthy();
  expect(events.find((body) => body.kind === "session_opened")).toMatchObject({
    agent_profile_name: key,
    provider: "codex",
    model: "gpt-6.2-sol",
    effort: "medium",
  });
  const { result } = await rpc(page, "run.get", { run_id: run });
  expect(result.sessions).toMatchObject([{ agent_profile: "reviewer", model: "gpt-6.2-sol" }]);
  expect(JSON.stringify(result)).not.toContain("workflow-role-");
  expect(yunta.workflow("check")).toBe(source);
});

test("one assignment applies across projects and a project can override and reset it", async ({
  page,
  yunta,
}, info) => {
  test.setTimeout(90000);
  await yunta.start();
  const agents = (layer: "shared" | "project") =>
    page.goto(
      yunta.at(
        layer === "project" ? "/settings/project?project=default#roles" : "/settings/execution",
      ),
      { waitUntil: "networkidle" },
    );
  const preview = page.getByRole("list", { name: "Workflow roles" });
  const profile = page.getByRole("combobox", { name: "Agent profile for reviewer" });
  await agents("shared");
  await page.getByRole("button", { name: "Add agent profile", exact: true }).click();
  await page.getByRole("textbox", { name: "Profile name" }).fill("auditor");
  await page.keyboard.press("Enter");
  await page
    .getByRole("radiogroup", { name: "Model" })
    .getByRole("radio", { name: /Haiku/ })
    .first()
    .click();
  await page.keyboard.press("Escape");
  await save(page, "Save for Personal");
  await settingsTopic(page, "Workflow roles");
  await page.getByRole("button", { name: "Assign role" }).click();
  const dialog = page.getByRole("dialog", { name: "Assign a workflow role" });
  await dialog.getByLabel("Workflow role", { exact: true }).fill("reviewer");
  await dialog
    .getByRole("combobox", { name: "Agent profile", exact: true })
    .selectOption("auditor");
  await capture(page, info.project.name, "assign");
  await dialog.getByRole("button", { name: "Add assignment" }).click();
  await expect(profile).toHaveValue("auditor");
  await save(page, "Save for Personal");
  expect(yunta.config()).not.toContain("assignments");
  await agents("project");
  await expect(page.getByRole("tabpanel", { name: "Agents" })).toBeVisible();
  await expect(profile).toHaveValue("auditor");
  await expect(page.getByRole("button", { name: "Reset reviewer" })).toHaveCount(0);
  await capture(page, info.project.name, "inherited");
  await profile.selectOption("team");
  await expect(page.getByRole("button", { name: "Reset reviewer" })).toBeVisible();
  await page.getByRole("button", { name: "Review changes" }).click();
  const review = page.getByRole("dialog", { name: "Review changes" });
  await expect(review).toContainText("reviewer");
  await capture(page, info.project.name, "review");
  await review.getByRole("button", { name: "Back to settings" }).click();
  await save(page);
  expect(yunta.config()).toMatch(/reviewer["']?:\s*["']?team/);
  await newRunOf(page, "check");
  await expect(preview).toContainText(/reviewer.*team.*project assignment.*Opus/i);
  await capture(page, info.project.name, "project");
  await agents("project");
  await expect(page.getByRole("tabpanel", { name: "Agents" })).toBeVisible();
  await page.getByRole("button", { name: "Reset reviewer" }).click();
  await expect(profile).toHaveValue("auditor");
  await save(page);
  await capture(page, info.project.name, "reset");
  await accessible(page);
  await newRunOf(page, "check");
  await expect(preview).toContainText(/reviewer.*auditor.*shared assignment.*Haiku/i);
  expect(yunta.workflow("check")).toBe(source);
});
