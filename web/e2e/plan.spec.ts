// The plan of a run as its card says it, against a real daemon whose agent is its protocol double:
// a person reads it, follows it, writes on it and asks for another one. And every card the
// repository records, read whole at each width.

import fs from "node:fs";
import path from "node:path";
import { expect, type Page } from "@playwright/test";
import { capture } from "./capture";
import { unreadable } from "./fits";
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
const QUESTION = "Build it like this?";
const test = testOver({
  files: Object.fromEntries(FILES.map((file: string) => [file, "// A line.\n".repeat(40)])),
  config: `project: { base: main }
runners:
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
    message: ${QUESTION}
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
  await expect(window.box.getByRole("heading", { name: QUESTION })).toBeVisible({
    timeout: 40_000,
  });
  return { ...window, card: page.getByRole("region", { name: "Plan", exact: true }) };
}

test("reads a plan, follows it and writes on it", async ({ page, yunta }, info) => {
  await yunta.start({ plan: PLAN });
  const { box, card, evidence, text, uncover, asks, confirmation } = await planned(page);
  await expect(card.getByText("No webhook retry waits more than 30 seconds")).toBeVisible();
  await accessible(page);
  await capture(page, "plan");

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
  await asks("Ask for changes with this note");
  await expect(confirmation).toContainText("Say who looks at the dashboard.");
  await accessible(page);
});

/** The widths of a wide screen, a laptop, a tablet, a phone and a small phone. */
const WIDTHS = [1440, 1024, 728, 390, 360];

test("is read whole at every width, whatever the plan", async ({ page, yunta }, info) => {
  test.skip(info.project.name !== "chromium-desktop", "It goes through the widths by itself");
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
  await yunta.start({ plan: PLAN });
  await planned(page);
  for (const [name, card] of all) {
    shown = card;
    await page.reload({ waitUntil: "networkidle" });
    await expect(page.locator(".plan-card")).toBeVisible();
    for (const width of WIDTHS) {
      await page.setViewportSize({ width, height: 900 });
      expect(await unreadable(page, ".plan-card"), `${name} at ${width}`).toEqual([]);
      expect(await overflowOf(page), `${name} at ${width}`).toBeLessThanOrEqual(0);
    }
  }
});
