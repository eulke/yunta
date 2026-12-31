// The plan of a run as its card says it, against a real daemon whose agent is its protocol double:
// a person reads it, follows it, writes on it, asks for another one and says yes to it with another
// way for the run to go on. And every card the repository records, read whole at each width and with
// the colors of the system.

import fs from "node:fs";
import path from "node:path";
import { expect, type Page } from "@playwright/test";
import { capture } from "./capture";
import { lostToSystemColors, unreadable } from "./fits";
import { newRunOf } from "./newRun";
import { testOver } from "./ownDaemon";
import { accessible, overflowOf, runWindow } from "./runWindow";

const DATA = path.join(import.meta.dirname, "../../crates/testkit/data");
const read = (file: string) => JSON.parse(fs.readFileSync(path.join(DATA, file), "utf8"));

/** The project of the walk has no toolchain, so a search that fails today proves each step. */
const PLAN = read("plans/fix.json");
for (const { criteria } of PLAN.steps) {
  for (const criterion of criteria) criterion.cmd = 'grep -q "up to 30 seconds" docs/webhooks.md';
}
const FILES = PLAN.sources.read.filter((source: string) => source.includes("/"));
const REQUEST = "Webhook retries end up waiting for hours. Cap the wait at 30 seconds.";
/** What the workflow adds to the words Yunta takes from the plan. */
const ADDS = "Deploys stop on Friday at noon.";
/** The widths of a wide screen, a laptop, a tablet, a phone and a small phone. */
const WIDTHS = [1440, 1024, 728, 390, 360];
const test = testOver({
  files: Object.fromEntries(FILES.map((file: string) => [file, "// A line.\n".repeat(40)])),
  config: `project: { base: main }
agent_profiles:
  builder: { provider: claude, model: opus, effort: high }
`,
  workflows: {
    build: `  plan:
    kind: agent
    permissions: read
    network: none
    prompt: Plan it. \${inputs.request}
    outputs: { tasks: tasks }
  approve-plan:
    kind: gate
    after: [plan]
    ask: always
    message: ${ADDS}
    shows: [nodes.plan.tasks]
    options:
      - { id: approve, label: Approve plan }
      - { id: adjust, label: Ask for changes, to: plan, max: 2 }
  implement:
    kind: tasks
    plan: nodes.plan.tasks
    after: [approve-plan]
    prompt: Build the step you are given
`,
  },
});
test.setTimeout(120_000);
// Two pixels to a point, as the pictures of the manual have.
test.use({ actionTimeout: 10_000, deviceScaleFactor: 2 });

/** Starts a run that plans, and waits until it asks about its plan. */
async function planned(page: Page) {
  await newRunOf(page, "build");
  await page.getByRole("textbox", { name: "Request" }).fill(REQUEST);
  await page.getByRole("button", { name: "Start run", exact: true }).click();
  const window = runWindow(page);
  // It is the workflow's own, under what the yes starts.
  await expect(window.box.getByText(ADDS, { exact: true })).toBeVisible({ timeout: 40_000 });
  return { ...window, card: page.getByRole("region", { name: "Plan", exact: true }) };
}

test("reads a plan, follows it and writes on it", async ({ page, yunta }, info) => {
  await yunta.start({ plan: PLAN });
  const { box, card, evidence, text, uncover, asks, confirmation } = await planned(page);
  await expect(card.getByText("No webhook retry waits more than 30 seconds")).toBeVisible();
  await accessible(page);
  await capture(page, "plan");

  if (info.project.name === "chromium-desktop") {
    const viewport = page.viewportSize();
    for (const [width, height] of [
      [568, 320],
      [667, 375],
      [640, 400],
    ]) {
      await page.setViewportSize({ width, height });
      const thread = page.locator(".run-thread-pane");
      await expect(thread, `history at ${width} × ${height}`).toBeVisible();
      for (const name of [/^Ask for changes/, /^Approve plan/]) {
        const action = box.getByRole("button", { name });
        await action.focus();
        await expect(action).toBeInViewport({ ratio: 1 });
        // A fixed navigation bar can cover an answer that is still in the viewport.
        await action.click({ trial: true });
      }
    }
    await page.setViewportSize({ width: 1280, height: 800 });
    await page.evaluate(() => {
      document.documentElement.style.fontSize = "200%";
    });
    expect(await overflowOf(page)).toBeLessThanOrEqual(0);
    await page.evaluate(() => {
      document.documentElement.style.removeProperty("font-size");
    });
    if (viewport) await page.setViewportSize(viewport);

    // A partially scrolled file link can receive focus behind the sticky plan index.
    const files = card.locator(".plan-facts dd > button").first();
    await files.evaluate((button) => {
      const pane = button.closest(".run-scroll");
      if (!pane) throw new Error("Missing run history");
      const rect = button.getBoundingClientRect();
      pane.scrollTop += rect.top - pane.getBoundingClientRect().top + rect.height / 2;
    });
    await files.focus();
    await expect(files).toBeFocused();
    expect(
      await files.evaluate((button) => {
        const { x, y, width, height } = button.getBoundingClientRect();
        return (
          width >= 24 &&
          height >= 24 &&
          button.contains(document.elementFromPoint(x + width / 2, y + height / 2))
        );
      }),
    ).toBe(true);
  }

  // The number of a step opens it beside the card, and closing it gives the place back.
  const chip = card.getByRole("button", { name: "Step 1", exact: true }).first();
  await chip.click();
  await expect(evidence.getByRole("heading", { level: 2 })).toHaveText(
    "1. Cap the wait at 30 seconds",
  );
  await accessible(page);
  await uncover();
  await expect(chip).toBeInViewport();
  await expect(chip).toBeFocused();

  // A name of the index goes to its part, and takes the keyboard there.
  await card
    .getByRole("navigation", { name: "Plan" })
    .getByRole("button", { name: "Choices" })
    .click();
  const choices = card.locator("[data-kind=choices]");
  await expect(choices).toBeFocused();
  await expect(
    choices.getByRole("heading", { name: "Where does the limit live?" }),
  ).toBeInViewport();

  // Another way goes to the note with one press, and comes out of it with the next.
  const notes = box.locator(".run-note");
  const other = choices.getByRole("listitem").filter({ hasText: "A setting per customer" });
  await other.getByRole("button", { name: /^Prefer this/ }).click();
  await expect(notes).toHaveCount(1);
  await expect(notes).toContainText("Prefer: A setting per customer");
  await other.getByRole("button", { name: /^In your note/ }).click();
  await expect(notes).toHaveCount(0);
  await expect(other.getByRole("button", { name: /^Prefer this/ })).toBeVisible();

  // Any part takes a note: a pointer over it, or a finger on it, brings the way to quote it.
  const risk = card.getByRole("row").filter({ hasText: "A server that is coming back" });
  if (info.project.use.hasTouch) await risk.getByRole("rowheader").tap();
  else await risk.hover();
  await risk.getByRole("button", { name: "Quote in note" }).click();
  await expect(text).toBeFocused();
  await text.fill("Say who looks at the dashboard.");
  const send = await asks("Request changes");
  await expect(send).toHaveAccessibleName("Request changes");
  await expect(confirmation).toContainText("Say who looks at the dashboard.");
  await accessible(page);
});

test("says yes to a plan with another way to go on, without a mouse, and the run holds it", async ({
  page,
  yunta,
}, info) => {
  await yunta.start({ plan: PLAN });
  const { box, confirmation, evidence, reads } = await planned(page);
  const opens = box.locator(".run-leeway").getByRole("button");
  const ways = box.getByRole("radiogroup", { name: "Only for this plan" });
  await expect(opens).toHaveText("on its own");
  await opens.focus();
  await page.keyboard.press("Enter");
  await expect(ways).toBeVisible();
  await expect(opens).toBeFocused();
  await accessible(page);
  await capture(page, "plan-ways");
  await expect(box.getByRole("heading", { level: 2 })).toBeInViewport({ ratio: 1 });
  await expect(ways).toBeInViewport({ ratio: 1 });
  if (info.project.name === "chromium-desktop") {
    const yes = box.getByRole("button", { name: /^Approve plan/ });
    for (const width of WIDTHS) {
      await page.setViewportSize({ width, height: 900 });
      expect(await unreadable(page, ".run-ways"), `at ${width}`).toEqual([]);
      expect(await overflowOf(page), `at ${width}`).toBeLessThanOrEqual(0);
      // On a short screen the ways scroll, and the answers stay.
      await page.setViewportSize({ width, height: 640 });
      await expect(yes, `at ${width}`).toBeInViewport({ ratio: 1 });
    }
    await page.setViewportSize({ width: 1440, height: 900 });
  }

  await page.keyboard.press("Tab");
  await expect(ways.getByRole("radio", { name: "Go on and say so" })).toBeFocused();
  await page.keyboard.press("ArrowDown");
  await expect(ways.getByRole("radio", { name: "Always ask first" })).toBeChecked();
  await page.keyboard.press("Escape");
  await expect(ways).toBeHidden();
  await expect(opens).toBeFocused();
  await expect(opens).toHaveText("asks you before it goes outside the plan");

  await box.getByRole("button", { name: /^Approve plan/ }).press("Enter");
  await expect(confirmation).toContainText("It asks you before it goes outside the plan");
  await expect(confirmation).toContainText("Only for this plan.");
  const accepts = confirmation.getByRole("checkbox");
  if (await accepts.count()) await accepts.press("Space");
  const sign = confirmation.locator(".run-bar [data-main]");
  await confirmation.locator(".run-to-sign").evaluate((all) => all.scrollTo(0, all.scrollHeight));
  await expect(sign).toBeEnabled();
  await sign.press("Enter");
  await expect(confirmation).toBeHidden();

  await reads("Events");
  const answer = evidence.getByRole("listitem").filter({ hasText: "decision_resolved" });
  await answer.locator("summary").press("Enter");
  await expect(answer.locator("pre")).toContainText('"picked": "ask"');
});

/** Every card and every drawing the repository records, one after another in the same run. */
async function* everyCard(page: Page): AsyncGenerator<string> {
  const { cards, drawings } = read("plan_cards.json");
  const picture = (painted: unknown) => ({
    title: "Plan",
    blocks: [
      {
        id: "picture",
        heading: "The drawing",
        body: { kind: "picture", painted, place: { part: { kind: "picture" } } },
      },
    ],
  });
  const all: (readonly [string, unknown])[] = [
    ...Object.entries<{ card: unknown }>(cards).map(([name, { card }]) => [name, card] as const),
    ...Object.entries(drawings).map(([kind, painted]) => [kind, picture(painted)] as const),
  ];
  let shown: unknown = null;
  await page.route("**/rpc", async (route) => {
    if (!shown || route.request().postDataJSON().method !== "run.thread") return route.fallback();
    const response = await route.fetch();
    const answer = await response.json();
    for (const { body } of answer.result.entries) if (body.kind === "plan") body.card = shown;
    await route.fulfill({ response, json: answer });
  });
  await planned(page);
  for (const [name, card] of all) {
    shown = card;
    await page.reload({ waitUntil: "networkidle" });
    await expect(page.locator(".plan-card")).toBeVisible();
    yield name;
  }
}

test("is read whole at every width, whatever the plan", async ({ page, yunta }, info) => {
  test.skip(info.project.name !== "chromium-desktop", "It goes through the widths by itself");
  await yunta.start({ plan: PLAN });
  for await (const name of everyCard(page)) {
    for (const width of WIDTHS) {
      await page.setViewportSize({ width, height: 900 });
      expect(await unreadable(page, ".plan-card"), `${name} at ${width}`).toEqual([]);
      expect(await overflowOf(page), `${name} at ${width}`).toBeLessThanOrEqual(0);
    }
  }
});

test("keeps every drawing with the colors of the system", async ({ page, yunta }, info) => {
  test.skip(info.project.name !== "chromium-desktop", "The colors are the same on every screen");
  await yunta.start({ plan: PLAN });
  for await (const name of everyCard(page)) {
    expect(await lostToSystemColors(page, ".plan-card"), name).toEqual([]);
  }
});
