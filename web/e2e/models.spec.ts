// Exact models, from the pill to the run they start, against a real daemon whose CLIs are the
// protocol doubles.

import { expect, type Locator, type Page } from "@playwright/test";
import { newRunOf } from "./newRun";
import { agent, testOver } from "./ownDaemon";
import { accessible, overflowOf, runWindow } from "./runWindow";

const CONFIG = `# The profiles of the team
project: { base: main }
agent_profiles:
  builder: { provider: claude, model: opus, effort: high }
  reviewer: { provider: codex, model: gpt-6.2-sol, effort: medium }
`;

const WORKFLOWS = {
  tidy: agent("tidy"),
  build:
    agent("plan") +
    agent("implement", "    after: [plan]\n") +
    agent("review", "    after: [implement]\n    role: reviewer\n"),
};

const test = testOver({ config: CONFIG, workflows: WORKFLOWS });
test.setTimeout(90_000);
test.use({ actionTimeout: 10_000 });

const pill = (page: Page) => page.getByRole("button", { name: /^Model: / });
const model = (page: Page, name: string) =>
  page.getByRole("radiogroup", { name: "Model" }).getByRole("radio", { name });

const start = (page: Page) => page.getByRole("button", { name: "Start run", exact: true }).click();

/** Waits for the run on screen to finish, each step on the model of `ran`. */
async function finishedOn(page: Page, ran: Record<string, string>) {
  await expect(page).toHaveURL(/\/runs\/[0-9A-Z]+/, { timeout: 15_000 });
  await expect(page.locator(".run-head .run-status")).toHaveText(/^Finished/i, { timeout: 30_000 });
  const { evidence, reads, uncover } = runWindow(page);
  await reads("Steps");
  for (const [step, words] of Object.entries(ran)) {
    await expect(
      evidence.locator(".run-steps").getByRole("listitem").filter({ hasText: step }),
    ).toContainText(words);
  }
  await uncover();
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

test("chooses the model of one step, and the others keep their profile's", async ({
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

test("runs a model of another provider when the CLI of the profile is not here, for that run alone", async ({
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

/** Opens the row of `step` in the thread, once the run is over and closed it. */
async function opened(page: Page, step: string) {
  const row = page.locator(`[id^="entry-step:${step}:"]`);
  const head = row.getByRole("button", { name: new RegExp(`\\b${step}\\b`) });
  await expect(head).toHaveAttribute("aria-expanded", "false");
  await head.click();
  return { row, head };
}

test("keeps the model a person picked when its CLI goes on with another, and says who wrote what", async ({
  page,
  yunta,
}) => {
  await yunta.start({ flagged: "claude-opus-5-6" });
  await newRunOf(page, "tidy");
  await start(page);
  await finishedOn(page, { tidy: "Opus 5.6 then Haiku 5.5 flagged request" });
  const { evidence, reads, uncover, text } = runWindow(page);

  // A row that gives its room away to the cost breaks a name by its letters.
  await reads("Usage");
  const session = evidence
    .getByRole("region", { name: "By session" })
    .getByRole("listitem")
    .filter({ hasText: "tidy" });
  await expect(session).toContainText(/Opus 5\.6\s*then\s*Haiku 5\.5\s*visit 1/);
  const lines = await session.getByText("Haiku 5.5", { exact: true }).evaluate((it) => {
    const words = document.createRange();
    words.selectNodeContents(it.lastChild ?? it);
    return words.getClientRects().length;
  });
  expect(lines).toBe(1);

  await uncover();
  const { row } = await opened(page, "tidy");
  const said = row.locator(".run-prose");
  // The double also says what its tool answered.
  const own = /^I read the request\.(\{.*\})?$/;
  await expect(said).toHaveText([own, /^The summary is in\.\s*Haiku 5\.5$/]);
  const relay = row.getByRole("button", { name: "Opus 5.6 then Haiku 5.5, flagged request" });
  await expect(relay).toHaveAttribute("aria-expanded", "false");
  await relay.click();
  await expect(row).toContainText(
    "Opus 5.6 does not take requests flagged as unsafe. Claude Code chose Haiku 5.5. Choose who takes over",
  );
  await accessible(page);

  // Who wrote it is no part of what it wrote.
  await said.last().evaluate((it) => getSelection()?.selectAllChildren(it));
  await page.keyboard.press("ControlOrMeta+c");
  await text.focus();
  await page.keyboard.press("ControlOrMeta+v");
  await expect(text).toHaveValue(/^The summary is in\.\s*$/);
});

test("breaks a long name of a model, and no row gets wider for it", async ({ page, yunta }) => {
  const standIn = "corp/anthropic_claude_haiku_5_5_eu_west_regional_long_context";
  await yunta.start({ flagged: "claude-opus-5-6", standIn });
  await newRunOf(page, "tidy");
  await start(page);
  const name = standIn.replace("corp", "Corp");
  await finishedOn(page, { tidy: name });
  const { row } = await opened(page, "tidy");
  await row.getByRole("button", { name: /flagged request$/ }).click();
  // In the row, the relay, its sentence and after what it wrote.
  await expect(row.getByText(name)).toHaveCount(4);
  for (const width of [page.viewportSize()?.width ?? 0, 375, 320]) {
    await page.setViewportSize({ width, height: 844 });
    expect(await overflowOf(page)).toBeLessThanOrEqual(0);
    const sticksOut = await row.evaluate((it) => {
      const { right } = it.getBoundingClientRect();
      const words = [...it.querySelectorAll(".run-said, .run-said *")];
      return words.filter((one) => one.getBoundingClientRect().right > right + 1).length;
    });
    expect(sticksOut).toBe(0);
  }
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
  const { row } = await opened(page, "tidy");
  const relay = row.getByRole("button", { name: /^Opus 5.6 then Haiku 5.5/ });
  await relay.click();
  const { left } = await relay.evaluate((it) => it.getBoundingClientRect());
  for (const words of ["I read the request.", "The summary is in.", /^Opus 5.6 does not take/]) {
    const box = await row.getByText(words).evaluate((it) => {
      const text = document.createRange();
      text.selectNodeContents(it);
      return text.getBoundingClientRect().left;
    });
    expect(box - left).toBeCloseTo(26, 0);
  }

  const choose = page.getByRole("link", { name: "Choose who takes over" });
  // A window whose first screen of Settings ends over the profiles.
  await page.setViewportSize({ width: page.viewportSize()?.width ?? 0, height: 620 });
  await choose.click();
  const list = page.getByRole("dialog", { name: "If builder can't run" });
  await expect(list).toContainText(
    "The run stops and waits for you. On a flagged request, Claude Code goes on with a model it chooses.",
  );
  await expect(list.locator(":focus")).toHaveCount(1);
  await expect(page.locator(".profile-fallbacks button").first()).toBeInViewport();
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
  const { box, confirmation, asks } = runWindow(page);
  await expect(box.getByRole("heading", { name: /^Claude Code ran out of quota/ })).toHaveCount(1, {
    timeout: 30_000,
  });
  await expect(pill(page)).toHaveAccessibleName("Model: GPT 6.3 Astra, High effort, Codex");
  // The buttons take more than one line, and the model stays on the line of the one that uses it.
  const middle = async (control: Locator) => {
    const at = await control.boundingBox();
    return at && at.y + at.height / 2;
  };
  const goesOn = box.getByRole("button", { name: "Continue", exact: true });
  expect(await middle(pill(page))).toBeCloseTo((await middle(goesOn)) ?? 0, 0);
  const sign = await asks("Continue");
  await expect(
    confirmation.getByText("This run uses GPT 6.3 Astra · High from this step on."),
  ).toBeVisible();
  await expect(pill(page)).toHaveCount(0);
  await sign.click();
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
  const { box, signs } = runWindow(page);
  await expect(box.getByRole("heading", { name: /^Claude Code ran out of quota/ })).toBeVisible({
    timeout: 30_000,
  });
  await signs("Stop run");
  await expect(box.getByText(/The tidy step was using Opus 5.6/)).toBeVisible();
  // The picker opens over the box, which stays where it is. On a phone it covers the page, and what
  // it covers has no role until it closes, so the box is found by its place.
  const foot = page.locator(".run-foot");
  const stood = await foot.boundingBox();
  expect(stood).not.toBeNull();
  await pill(page).click();
  await expect(page.getByRole("dialog", { name: "Model" })).toBeVisible();
  expect(await foot.boundingBox()).toEqual(stood);
  await model(page, "Haiku 5.5").click();
  await page.keyboard.press("Escape");
  await expect(page.getByRole("dialog", { name: "Model" })).toHaveCount(0);
  await expect(pill(page)).toBeFocused();
  await expect(pill(page)).toHaveAccessibleName("Model: Haiku 5.5, High effort, Claude Code");
  await signs("Continue");
  await finishedOn(page, { tidy: "Haiku 5.5 · High" });
});

test("writes the rule of an agent profile, from the latest version to a fixed one and back", async ({
  page,
  yunta,
}) => {
  await yunta.start();
  await page.goto(yunta.at("/settings/project?project=default#profiles"), {
    waitUntil: "networkidle",
  });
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
  await page.goto(yunta.at("/settings/policy"), { waitUntil: "networkidle" });
  const of = (provider: string) => page.getByRole("group", { name: provider });
  await of("Claude Code").getByRole("radio", { name: "Some" }).check();
  await of("Claude Code").getByRole("checkbox", { name: "Opus 5.6" }).uncheck();
  await of("Codex").getByRole("radio", { name: "None" }).check();
  await page.getByRole("button", { name: /Save signed policy/ }).click();
  await page.getByRole("button", { name: "Sign & apply policy" }).click();
  await expect(page.getByText("Signed server policy activated.")).toBeVisible();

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

test("chooses a different role for a step in Studio", async ({ page, yunta }) => {
  await yunta.start();
  const before = yunta.workflow("build");
  await page.goto(yunta.at("/editor/build"), { waitUntil: "networkidle" });
  await page.getByLabel("Select node", { exact: true }).selectOption("review");
  await page.getByRole("button", { name: "Role: reviewer, GPT 6.2 Sol · Medium, Codex" }).click();
  await page.getByRole("radio", { name: /^builder/ }).click();
  await expect(
    page.getByRole("button", { name: "Role: builder, Opus 5.6 · High, Claude Code" }),
  ).toBeVisible();
  await page.getByRole("button", { name: "Save", exact: true }).click();
  await expect(page.getByText(/Saved build/)).toBeVisible();
  expect(yunta.workflow("build")).toBe(before.replace("role: reviewer", "role: builder"));
});

test("gives a workflow another default role in Studio, and leaves the rest of its defaults", async ({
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
    .getByRole("button", { name: "Default role: builder, Opus 5.6 · High, Claude Code" })
    .click();
  await page.getByRole("radio", { name: /^reviewer/ }).click();
  await expect(
    page.getByRole("button", { name: "Default role: reviewer, GPT 6.2 Sol · Medium, Codex" }),
  ).toBeVisible();
  await page.getByRole("button", { name: "Save", exact: true }).click();
  await expect(page.getByText(/Saved build/)).toBeVisible();
  expect(yunta.workflow("build")).toBe(before.replace("  role: builder", "  role: reviewer"));
});
