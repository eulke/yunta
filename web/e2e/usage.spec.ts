// What a run uses and where it stops, against a real daemon with a scripted provider.

import { expect, type Page } from "@playwright/test";
import { newRunOf } from "./newRun";
import { agent, testOver } from "./ownDaemon";
import { accessible, overflowOf, runWindow } from "./runWindow";

const test = testOver({
  config: `project: { base: main }
agent_profiles:
  builder: { provider: claude, model: opus, effort: high }
`,
  workflows: {
    build:
      agent("plan") +
      agent("implement", "    after: [plan]\n") +
      agent("review", "    after: [implement]\n"),
  },
});
test.setTimeout(90_000);
test.use({ actionTimeout: 10_000 });

const CLIS = { uses: 90_000 };

const limit = (page: Page) => page.getByRole("button", { name: /^Limit: / });
const used = (page: Page) => page.locator(".run-foot").getByRole("button", { name: /^Used / });
const start = (page: Page) => page.getByRole("button", { name: "Start run", exact: true }).click();

async function finished(page: Page) {
  await expect(page.locator(".run-head .run-status")).toHaveText(/^Finished/i, { timeout: 30_000 });
}

// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/server/src/dispatch.rs`, `web/src/protocol/toldRuns.ts`
test("the limit shows what the active step costs before the turn ends", async ({ page, yunta }) => {
  await yunta.start({
    builds: [
      {
        until: "false",
        turn: [
          { action: "usage", input: 1_190_000, output: 0, cached: 0 },
          { action: "wait_for_interrupt" },
        ],
      },
    ],
  });
  await newRunOf(page, "build");
  await limit(page).click();
  const cost = page.getByRole("textbox", { name: "Cost", exact: true });
  await cost.fill("25");
  await cost.press("Enter");
  await start(page);
  const current = page.locator(".run-step").getByText(/^\$\d+\.\d+$/);
  await expect(current).toBeVisible({ timeout: 30_000 });
  const amount = await current.innerText();
  await expect(used(page)).toHaveText(`${amount} / $25`);
  await expect(used(page)).toHaveAccessibleName(/in progress/);
});

test("stops at the limit a person writes, goes on with what they add, and says what it cost", async ({
  page,
  yunta,
}) => {
  await yunta.start(CLIS);
  await newRunOf(page, "build");
  await expect(limit(page)).toHaveAccessibleName("Limit: No limit");
  await limit(page).click();
  const cost = page.getByRole("textbox", { name: "Cost", exact: true });
  await cost.fill("1.50");
  await cost.press("Enter");
  await expect(limit(page)).toHaveAccessibleName("Limit: $1.50 limit");
  await start(page);

  const { asks, box, confirmation, evidence, uncover } = runWindow(page);
  await expect(
    box.getByRole("heading", { name: "The run reached its limit. How should it go on?" }),
  ).toBeVisible({ timeout: 30_000 });
  await expect(box).toContainText("$1.80, over the run's limit of $1.50.");
  const budget = box.locator(".run-bar").getByRole("button", { name: /^Used \$1\.80 of \$1\.50/ });
  await expect(budget).toHaveText("$1.80 / $1.50");
  await expect(budget.locator("circle[stroke-dasharray]")).toBeVisible();
  await accessible(page);
  await box.getByRole("textbox", { name: "Another amount" }).fill("$2");
  const sign = await asks("Grant this amount");
  await expect(confirmation).toContainText("New limit $3.50, $1.70 left");
  await expect(budget).toHaveText("$1.80 / $1.50");
  expect(await overflowOf(page)).toBeLessThanOrEqual(1);
  await expect(sign).toHaveText(/^Grant the run \$2 more/);
  await sign.click();
  await expect(confirmation).toBeHidden();
  await finished(page);

  await expect(used(page)).toHaveAccessibleName(/^Used \$2\.70/);
  await expect(used(page)).toHaveText("Used $2.70");
  await used(page).click();
  const card = page.getByRole("dialog", { name: "Usage" });
  await expect(card.getByRole("listitem").filter({ hasText: "Opus 5.6" })).toContainText("$2.70");
  await accessible(page);
  await card.getByRole("button", { name: "Open Usage" }).click();
  for (const step of ["plan", "implement", "review"]) {
    await expect(evidence.getByRole("listitem").filter({ hasText: step }).first()).toContainText(
      "$0.90",
    );
  }
  await evidence.getByRole("button", { name: "Receipt", exact: true }).click();
  await expect(evidence).toContainText('"amount": "2.7"');
  await uncover();

  await newRunOf(page, "build");
  await limit(page).click();
  await expect(page.getByRole("figure")).toContainText("What the last run of build cost.");
  await expect(page.getByRole("img", { name: "$2.70" })).toBeVisible();
});

test("a limit of Settings holds for the next run, and the one of a run takes its place", async ({
  page,
  yunta,
}) => {
  await yunta.start(CLIS);
  await page.goto(yunta.at("/settings/project"), { waitUntil: "networkidle" });
  const category = page.getByLabel("Configuration category");
  await expect(category).toBeAttached();
  if (await category.isVisible()) await category.selectOption({ label: "Limits" });
  else await page.getByRole("button", { name: "Limits", exact: true }).first().click();
  await page.getByRole("textbox", { name: "Each run: Cost" }).fill("1");
  await page.getByRole("button", { name: "Save", exact: true }).click();
  await expect.poll(() => yunta.config()).toContain('limits: {"cost_per_run":"$1"}');

  await newRunOf(page, "build");
  await expect(limit(page)).toHaveAccessibleName("Limit: $1 limit, set in Settings");
  await limit(page).click();
  await page.getByRole("textbox", { name: "Cost", exact: true }).fill("none");
  await page.keyboard.press("Escape");
  await expect(limit(page)).toHaveAccessibleName("Limit: No limit");
  await start(page);
  await finished(page);
  await expect(used(page)).toHaveAccessibleName(/^Used \$2\.70/);
});

test("says that a run may not fit in a plan that is nearly used, and starts it all the same", async ({
  page,
  yunta,
}) => {
  await yunta.start({ ...CLIS, weekUsed: 84 });
  await page.goto(yunta.at("/providers"), { waitUntil: "networkidle" });
  const week = page.getByRole("meter", { name: "Claude Code, Week" });
  await expect(week).toHaveAttribute("aria-valuetext", /^84% used\. Resets /);
  await accessible(page);

  await newRunOf(page, "build");
  const notice = page.locator(".low-plans");
  await expect(notice).toContainText("84% of the week is used in Claude Code. It resets ");
  await expect(notice).toContainText("This run may not fit. You can start anyway,");
  await accessible(page);
  expect(await overflowOf(page)).toBeLessThanOrEqual(1);
  await start(page);
  await finished(page);
});
