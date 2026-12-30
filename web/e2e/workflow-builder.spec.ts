// The bundled workflow interviews the person and revises its draft in a real run. Only the
// agent is scripted. The accepted revision must be the one that reopens in Studio.
// Reached by: packs/workflow-builder/workflows/workflow-builder.yaml, web/src/features/runs/WorkflowBuilder.tsx

import { expect } from "@playwright/test";
import { capture } from "./capture";
import { calls, handsIn } from "./doubles";
import { testOver } from "./ownDaemon";
import { accessible, overflowOf, runWindow } from "./runWindow";

const test = testOver({
  files: { Makefile: "test:\n\t@echo Passed\n" },
  workflows: { "local-check": "  check:\n    kind: command\n    script: make test\n" },
});
test.setTimeout(120_000);
test.use({ actionTimeout: 10_000, deviceScaleFactor: 2 });

const REQUEST = "Run the project tests and let me decide if we need another check.";
const ANSWER = "Let me review and rerun";
const NAME = "review-tests";
const REVISED = `version: 1
description: Run the project tests and review the result.
nodes:
  run-tests:
    kind: command
    script: make test
    on_failure: { command: ask }
  review:
    kind: gate
    ask: always
    after: [run-tests]
    message: Do the tests cover what you need?
    options:
      - { id: accept, label: Accept }
      - { id: rerun, label: Check again, to: run-tests, max: 2 }
`;
const FIRST = REVISED.replace("max: 2", "max: 1");

const turnForStep = (step: `${string}@${number}`, ...turn: unknown[]) => ({
  until: `[ "$YUNTA_STEP" != "${step}" ]`,
  turn,
});
const says = (text: string) => ({ action: "voice", text: `${text}\n` });
const revised = turnForStep(
  "draft@2",
  says("You can rerun the tests twice."),
  calls("answer_note", { note: 1, answer: "The review allows two reruns." }),
  handsIn("source", REVISED),
);
const builds = [
  turnForStep(
    "interview@1",
    calls("ask", {
      questions: [
        {
          id: "when-done",
          type: "choice",
          text: "What should happen when the tests pass?",
          values: [ANSWER, "Ask for approval", "Finish automatically"],
        },
        { id: "extra", type: "choice", text: "Extra runs allowed", values: ["1", "2", "3"] },
      ],
    }),
  ),
  turnForStep(
    "interview@2",
    says("Review the tests and rerun them if needed."),
    handsIn(
      "brief",
      "Run make test, ask for help on failure and let me review or rerun on success.",
    ),
  ),
  turnForStep("draft@1", says("Run make test again once after review."), handsIn("source", FIRST)),
  revised,
];

test("interviews, revises, previews and saves the accepted workflow", async ({ page, yunta }) => {
  await yunta.start({ builds });
  await page.goto(yunta.at("/editor"));
  await page.getByRole("button", { name: "New workflow", exact: true }).click();
  await page.getByRole("textbox", { name: "What task do you repeat?" }).fill(REQUEST);
  await capture(page, "builder-start");
  await page.getByRole("button", { name: "Start guided run" }).click();

  const { box, signs, confirmation } = runWindow(page);
  const questions = page.getByRole("region", { name: "Questions", exact: true });
  await expect(questions).toBeVisible({ timeout: 40_000 });
  await questions.getByRole("radio", { name: ANSWER }).check();
  const count = questions.getByRole("combobox", { name: "Extra runs allowed" });
  await count.selectOption("2");
  await questions.getByRole("button", { name: /Increase/ }).click();
  await expect(count).toHaveValue("3");
  await expect(questions.getByRole("button", { name: /Increase/ })).toBeDisabled();
  await count.selectOption("1");
  await expect(questions.getByRole("button", { name: /Decrease/ })).toBeDisabled();
  await accessible(page);
  await capture(page, "builder-interview");
  await signs("Send answers");

  const preview = page.getByRole("region", { name: "Workflow preview" });
  const view = (name: string) => preview.getByRole("button", { name, exact: true });
  const accept = box.getByRole("button", { name: "Accept the draft", exact: true });
  const narrow = await page.getByRole("button", { name: "View draft" }).isVisible();
  const showDraft = async () => {
    await expect(accept).toBeEnabled({ timeout: 40_000 });
    if (narrow) await page.getByRole("button", { name: "View draft" }).click();
    await expect(view("Valid")).toBeVisible();
  };
  const backToChat = page.getByRole("button", { name: "Conversation" });
  const conversation = async () => {
    if (narrow) await backToChat.click();
  };
  const source = preview.getByRole("textbox", { name: "Workflow YAML" });
  await showDraft();
  await view("YAML").click();
  await expect(source).toHaveValue(FIRST);
  await conversation();
  await box.getByRole("textbox", { name: "What should change?" }).fill("Allow two reruns.");
  await signs("Request changes with this note");

  await showDraft();
  await view("YAML").click();
  await expect(source).toHaveValue(REVISED);
  await view("Steps").click();
  const steps = preview.getByRole("list", { name: "Workflow steps" });
  await expect(steps).toContainText("make test");
  await expect(steps).toContainText("Check again");
  await view("Map").click();
  await expect(preview.getByText("Run tests", { exact: true })).toBeVisible();
  await expect(preview.getByText("Review", { exact: true })).toBeVisible();
  expect(await overflowOf(page)).toBeLessThanOrEqual(0);
  await accessible(page);
  await capture(page, "builder-map");

  await view("Try a case").click();
  await view("If it fails").click();
  await expect(preview).toContainText("ask for help");
  await view("Start over").click();
  await view("If it passes").click();
  await expect(view("Check again · 2 left")).toBeVisible();
  if (narrow) await expect(backToChat).toBeInViewport({ ratio: 1 });
  await expect(view("Map")).toBeInViewport({ ratio: 1 });
  await capture(page, "builder-case");
  await view("Check again · 2 left").click();
  await view("If it passes").click();
  await view("Check again · 1 left").click();
  await view("If it passes").click();
  await expect(view("Check again · 0 left")).toBeDisabled();
  await view("Accept").click();
  await expect(preview).toContainText("End of this path.");
  await view("Close").click();
  await expect(view("Try a case")).toBeFocused();
  if (narrow) await expect(backToChat).toBeInViewport({ ratio: 1 });
  await conversation();

  await accept.click();
  const save = confirmation.getByRole("button", { name: "Approve & save" });
  await expect(save).toBeDisabled();
  await confirmation.getByRole("textbox", { name: "Workflow name" }).fill(NAME);
  await expect(save).toBeEnabled();
  if (narrow) {
    await page.getByRole("button", { name: "View draft" }).click();
    await page.keyboard.press("Control+Enter");
    await page.keyboard.press("Escape");
    await expect(page.getByRole("button", { name: "View draft" })).toBeFocused();
    await expect(save).toBeEnabled();
  }
  expect(() => yunta.workflow(NAME)).toThrow(/ENOENT/);
  await capture(page, "builder-save");
  await save.click();
  const use = page.getByRole("link", { name: "Use this workflow" });
  await expect(use).toBeVisible({ timeout: 40_000 });
  expect(yunta.workflow(NAME)).toBe(REVISED);
  await accessible(page);
  await capture(page, "builder-saved");
  const next = await use.evaluate((link: HTMLAnchorElement) => link.href);
  await page.getByRole("link", { name: "Open in Studio" }).click();
  await page.getByRole("tab", { name: "YAML" }).click();
  await expect(page.getByRole("region", { name: "Workflow YAML editor" })).toContainText("max: 2");
  await page.goto(next);
  await expect(page.getByRole("button", { name: `Workflow: ${NAME}` })).toBeVisible();
});

test("compares a finished run, corrects a failed check and saves after reopening", async ({
  page,
  yunta,
}) => {
  await yunta.start({
    builds: [
      turnForStep(
        "interview@1",
        says("Add a review."),
        handsIn("brief", "Add a review to the project test."),
      ),
      turnForStep(
        "draft@1",
        says("Check the project."),
        handsIn("source", "version: 1\nnodes:\n  check: { kind: missing }\n"),
      ),
      revised,
    ],
  });
  await page.goto(yunta.at("/new?workflow=local-check"));
  await page.getByRole("button", { name: "Start run", exact: true }).click();
  const link = page.getByRole("link", { name: "Build from this run" });
  await expect(link).toBeVisible({ timeout: 40_000 });
  const id = new URL(page.url()).pathname.split("/").at(-1) ?? "";
  await link.click();
  const context = page.getByRole("status", { name: "What the builder sees" });
  await expect(context).toContainText(`local-check (run ${id})`);
  await expect(context).toContainText("Visited steps · check");
  await page.getByRole("textbox", { name: "What should change? (optional)" }).fill("Add review.");
  await page.getByRole("button", { name: "Start guided run" }).click();
  const { box, asks, confirmation } = runWindow(page);
  const accept = box.getByRole("button", { name: "Accept the draft", exact: true });
  await expect(accept).toBeVisible({ timeout: 40_000 });
  const narrow = await page.getByRole("button", { name: "View draft" }).isVisible();
  const openDraft = async () => {
    if (narrow) await page.getByRole("button", { name: "View draft" }).click();
  };
  const back = async () => {
    if (narrow) await page.getByRole("button", { name: "Conversation" }).click();
  };
  await openDraft();
  const issues = page.getByRole("region", { name: "Draft issues" });
  await expect(issues).toContainText("Request a fix");
  const problem = await issues.locator("p").first().innerText();
  await capture(page, "builder-diagnostic");
  await back();
  await expect(accept).toBeDisabled();
  const message = box.getByRole("textbox", { name: "What should change?" });
  await message.fill("Add the missing steps.");
  await expect(box.getByRole("button", { name: /Request changes with this note/ })).toBeEnabled();
  await message.clear();
  const send = await asks("Request a fix");
  await expect(confirmation).toContainText(problem);
  await send.click();
  await expect(confirmation).toBeHidden();
  await expect(accept).toBeEnabled({ timeout: 40_000 });
  await page.reload();
  await expect(accept).toBeEnabled();
  await openDraft();
  await page.getByText("Compare with local-check").click();
  await expect(page.getByText("run-tests · review", { exact: true })).toBeVisible();
  await expect(page.getByRole("link", { name: /^Run / })).toHaveAttribute("href", `/runs/${id}`);
  await capture(page, "builder-compare");
  await back();
  await accept.click();
  await confirmation.getByRole("button", { name: "Accept only" }).click();
  const name = page.getByRole("textbox", { name: "Workflow name" });
  await expect(confirmation).toBeHidden();
  await expect(name).toBeVisible();
  await page.reload();
  await name.fill("local-check");
  const save = page.getByRole("button", { name: "Save workflow", exact: true });
  await expect(page.getByText(/this name already exists/)).toBeVisible();
  await expect(save).toBeDisabled();
  await name.fill(NAME);
  await save.click();
  await expect(page.getByRole("link", { name: "Use this workflow" })).toBeVisible();
  expect(yunta.workflow("local-check")).not.toContain("review");
  expect(yunta.workflow(NAME)).toBe(REVISED);
});
