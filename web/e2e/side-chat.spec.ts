// The side chat of a run, against a real daemon whose Codex is its protocol double.

import { expect } from "@playwright/test";
import { newRunOf } from "./newRun";
import { agent, testOver } from "./ownDaemon";
import { runWindow } from "./runWindow";

const test = testOver({
  config: `project: { base: main }
runners:
  builder: { provider: codex, model: gpt-6.2-sol, effort: medium }
`,
  workflows: {
    look: `${agent("look")}  review:
    kind: gate
    after: [look]
    ask: always
    message: Approve what it found?
    options:
      - { id: approve, label: Approve }
      - { id: adjust, label: Request adjustment, to: look, max: 2 }
`,
  },
});
test.setTimeout(90_000);
test.use({ actionTimeout: 10_000 });

test("asks about the run without touching it, and takes the words to the box", async ({
  page,
  yunta,
}, info) => {
  await yunta.start({
    codexAlone: true,
    answers: "It waits for you at `review`. {marker} <draft>Name the limit.</draft>",
  });
  await newRunOf(page, "look");
  await page.getByRole("button", { name: "Start run", exact: true }).click();
  const { box, text, chat, uncover } = runWindow(page);
  await expect(box.getByRole("heading", { name: "Approve what it found?" })).toBeVisible({
    timeout: 30_000,
  });
  const id = new URL(page.url()).pathname.split("/")[2] ?? "";
  const before = yunta.events(id);

  await page.getByRole("button", { name: "Side chat" }).click();
  const question = chat.getByRole("textbox", { name: "Question about this run" });
  // Opened with a finger it covers nothing with a keyboard until the person touches the text.
  if (info.project.use.hasTouch) await question.tap();
  await expect(question).toBeFocused();
  await page.keyboard.type("Where is it?");
  await page.keyboard.press("Enter");
  await expect(chat.getByText("Where is it?")).toBeVisible();
  const answer = chat.locator(".run-prose");
  await expect(answer).toHaveText("It waits for you at review.");
  // The mark in its words is a place of the run that a person can go to.
  await expect(chat.locator(".run-cites").getByRole("button")).toHaveCount(1);

  // It stays there for who asked, and nothing of it is in the run.
  await page.reload({ waitUntil: "networkidle" });
  if (!(await chat.isVisible())) await page.getByRole("button", { name: "Side chat" }).click();
  await expect(answer).toHaveText("It waits for you at review.");
  expect(yunta.events(id)).toBe(before);

  await chat.getByRole("button", { name: "Add to my note" }).click();
  await expect(text).toHaveValue("Name the limit.");
  await uncover();
  await expect(box.getByRole("button", { name: /with this note/ })).toBeVisible();
  expect(yunta.events(id)).toBe(before);
});

test("covers a phone whole: no key signs what is under it, and one thing opens at a time", async ({
  page,
  yunta,
}, info) => {
  test.skip(info.project.name !== "chromium-mobile", "A wider screen shows them side by side");
  await yunta.start({ codexAlone: true });
  await newRunOf(page, "look");
  await page.getByRole("button", { name: "Start run", exact: true }).click();
  const { box, confirmation, evidence, chat, asks, uncover } = runWindow(page);
  await expect(box.getByRole("heading", { name: "Approve what it found?" })).toBeVisible({
    timeout: 30_000,
  });
  const id = new URL(page.url()).pathname.split("/")[2] ?? "";
  await asks("Approve");
  const before = yunta.events(id);

  await page.getByRole("button", { name: "Record", exact: true }).click();
  await expect(evidence).toBeVisible();
  await page.keyboard.press("Control+Enter");
  await page.keyboard.press("a");
  await expect(chat).toBeVisible();
  await expect(evidence).toBeHidden();
  await uncover();
  await expect(confirmation).toBeVisible();
  expect(yunta.events(id)).toBe(before);

  await page.keyboard.press("Control+Enter");
  await expect(confirmation).toBeHidden();
  expect(yunta.events(id)).not.toBe(before);
});

test("keeps the last answer in sight when there is less room for it", async ({
  page,
  yunta,
}, info) => {
  await yunta.start({ codexAlone: true, answers: "It waits for you at `review`." });
  await newRunOf(page, "look");
  await page.getByRole("button", { name: "Start run", exact: true }).click();
  const { chat } = runWindow(page);
  await page.getByRole("button", { name: "Side chat" }).click();
  const question = chat.getByRole("textbox", { name: "Question about this run" });
  if (info.project.use.hasTouch) await question.tap();
  const answers = chat.locator(".run-prose");
  // More of them than fit, so the last one stands at the foot of the pane.
  for (let asked = 1; asked <= 5; asked += 1) {
    await question.fill(`Where is it, time ${asked}?`);
    await page.keyboard.press("Enter");
    await expect(answers).toHaveCount(asked);
    await expect(chat.getByRole("button", { name: "Stop" })).toBeHidden();
  }
  await expect(answers.last()).toBeInViewport({ ratio: 1 });
  const { width, height } = page.viewportSize() ?? { width: 0, height: 0 };
  await page.setViewportSize({ width, height: height - 160 });
  await expect(answers.last()).toBeInViewport({ ratio: 1 });
});
