// How far a step goes by itself, picked where a person keeps it: in Settings for every run, and in
// Studio for one step of a workflow. What a run does with it is `plan.spec.ts`.

import { expect, type Page } from "@playwright/test";
import { capture } from "./capture";
import { unreadable } from "./fits";
import { testOver } from "./ownDaemon";
import { accessible, overflowOf } from "./runWindow";

const test = testOver({
  config: `project: { base: main }
agent_profiles:
  builder: { provider: claude, model: opus }
`,
  workflows: {
    build: `  implement:
    kind: agent
    permissions: edit
    scope: [src/**]
    prompt: Build it
`,
  },
});
test.setTimeout(60_000);
test.use({ actionTimeout: 10_000 });

/** What is on screen is read whole and by everybody, and is no wider than the screen. */
async function reads(page: Page, selector: string) {
  await accessible(page);
  expect(await unreadable(page, selector)).toEqual([]);
  expect(await overflowOf(page)).toBeLessThanOrEqual(1);
}

test("is set for a project in Settings, and read back", async ({ page, yunta }) => {
  await yunta.start();
  await page.goto(yunta.at("/settings/project"), { waitUntil: "networkidle" });
  const search = page.getByLabel("Search settings");
  await search.fill("outside_plan");
  const setting = page.locator('[data-setting-path*="outside_plan"]');
  const ways = setting.getByRole("radiogroup");
  const save = page.getByRole("button", { name: "Save", exact: true });
  await expect(ways.getByRole("radio", { name: "Go on and say so" })).toBeChecked();
  await reads(page, '[data-setting-path*="outside_plan"]');

  await ways.getByRole("radio", { name: "Go on and say so" }).focus();
  await page.keyboard.press("ArrowDown");
  await expect(ways.getByRole("radio", { name: "Ask first in some cases" })).toBeChecked();
  await expect(setting.getByText("Name a place or a number of files.")).toBeVisible();
  await expect(save).toBeDisabled();
  await page.keyboard.press("Tab");
  await page.keyboard.type("migrations/**");
  await setting.getByRole("textbox", { name: /^Or past/ }).fill("4");
  await expect(save).toBeEnabled();
  await reads(page, '[data-setting-path*="outside_plan"]');
  await capture(page, "settings-outside-plan");
  await save.click();
  await expect(page.getByText("Configuration saved.")).toBeVisible();
  await expect(save).toHaveCount(0);
  expect(yunta.config()).toContain("{ ask_in: [migrations/**], ask_after_files: 4 }");

  await page.reload({ waitUntil: "networkidle" });
  await search.fill("outside_plan");
  await expect(ways.getByRole("radio", { name: "Ask first in some cases" })).toBeChecked();
  await expect(setting.getByRole("textbox", { name: "In these places 1" })).toHaveValue(
    "migrations/**",
  );
  await setting.getByRole("button", { name: /^Reset/ }).click();
  await expect(ways.getByRole("radio", { name: "Go on and say so" })).toBeChecked();
});

test("is set for one step in Studio", async ({ page, yunta }) => {
  await yunta.start();
  await page.goto(yunta.at("/editor/build"), { waitUntil: "networkidle" });
  await page.getByLabel("Select node", { exact: true }).selectOption("implement");
  const own = page.getByRole("combobox", { name: "Outside the plan" });
  await expect(own.locator("option:checked")).toHaveText("As in Settings");
  await own.selectOption({ label: "Ask first in some cases" });
  await page.getByRole("textbox", { name: "In these places 1" }).fill("migrations/**");
  await own.scrollIntoViewIfNeeded();
  await reads(page, ".studio-inspector .cases");
  await capture(page, "studio-outside-plan");
  await page.getByRole("button", { name: "Apply", exact: true }).click();
  await page.getByRole("button", { name: "Save", exact: true }).click();
  await expect(page.getByText(/Saved build/)).toBeVisible();
  expect(yunta.workflow("build")).toContain("outside_plan: { ask_in: [migrations/**] }");
});
