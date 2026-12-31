// What a yes to a plan starts, against a real daemon whose agent is its protocol double. The run
// takes a file the plan does not name, asks where the plan says that a person decides, waits for
// the step somebody else does, and its card ends as the receipt of what came out.

import fs from "node:fs";
import path from "node:path";
import { expect } from "@playwright/test";
import { capture } from "./capture";
import { unreadable } from "./fits";
import { newRunOf } from "./newRun";
import { testOver } from "./ownDaemon";
import { accessible, overflowOf, runWindow } from "./runWindow";

const DATA = path.join(import.meta.dirname, "../../crates/testkit/data");
const PLAN = JSON.parse(fs.readFileSync(path.join(DATA, "plans/fix.json"), "utf8"));
const [cap, attempt, guide] = PLAN.steps;
cap.criteria = [
  { cmd: "grep -q 30_000 src/retry.rs", proves: "No wait is over 30 seconds", proof: [] },
];
attempt.criteria = [
  { cmd: "grep -q checked src/attempt.rs", proves: "Attempt 64 waits too", proof: [] },
];
attempt.ask_first = { what: "Change how attempts are counted", when: "once the limit is in" };
delete guide.criteria;
delete guide.scope;
delete guide.changes;
Object.assign(guide, { who: "Ana", leaves: "The guide, published", depends_on: ["attempt"] });
const FILES = PLAN.sources.read.filter((source: string) => source.includes("/"));
/** The file that no step names, and why the first one needs it. */
const OUTSIDE = "docs/limits.md";
const WHY = "The page of limits says that waits have none.";

const test = testOver({
  files: Object.fromEntries(
    [...FILES, "tests/retry.rs", OUTSIDE].map((file: string) => [file, "// A line.\n".repeat(40)]),
  ),
  config: `project: { base: main }
agent_profiles:
  planner: { provider: claude, model: haiku }
  builder: { provider: claude, model: opus, effort: high }
`,
  workflows: {
    build: `  plan:
    kind: agent
    role: planner
    permissions: read
    network: none
    prompt: Plan it. \${inputs.request}
    outputs: { tasks: tasks }
  approve-plan:
    kind: gate
    after: [plan]
    ask: always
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
test.use({ actionTimeout: 10_000, deviceScaleFactor: 2 });

let calls = 0;
const writes = (file: string, content: string) => ({
  action: "request_write",
  call_id: `write-${++calls}`,
  path: file,
  content,
});

test("goes on by itself after the yes, and says what came out other than the plan", async ({
  page,
  yunta,
}) => {
  await yunta.start({
    plan: PLAN,
    builds: [
      {
        until: "grep -q 30_000 src/retry.rs",
        turn: [
          {
            action: "call_bridge_tool",
            tool: "go_outside_plan",
            arg: JSON.stringify({ files: [OUTSIDE], why: WHY }),
          },
          writes(OUTSIDE, "No wait is over 30 seconds.\n"),
          writes("src/retry.rs", "const MAX_RETRY_DELAY_MS: u64 = 30_000;\n"),
          { action: "voice", text: "The wait has a limit." },
        ],
      },
      {
        until: "grep -q checked src/attempt.rs",
        turn: [
          writes("src/attempt.rs", "// The doubling is checked.\n"),
          { action: "voice", text: "Attempt 64 gives a number." },
        ],
      },
    ],
  });
  await newRunOf(page, "build");
  await page.getByRole("textbox", { name: "Request" }).fill("Cap the wait of the retries.");
  await page.getByRole("button", { name: "Start run", exact: true }).click();
  const { box, signs } = runWindow(page);
  const card = page.locator(".plan-card");
  await expect(box.getByRole("heading", { name: /^Starts step 1\./ })).toBeVisible({
    timeout: 40_000,
  });
  await capture(page, "goes-on-1-asks");
  await signs("Approve plan");

  // Nobody is asked for the file. The step that asks first is where the run comes back.
  await expect(box.getByText("Change how attempts are counted?")).toBeVisible({ timeout: 60_000 });
  await capture(page, "goes-on-2-asks-first");
  await signs("Go ahead");
  await expect(box.getByText("Is step 3 done?")).toBeVisible({ timeout: 60_000 });
  await card
    .locator("[data-kind=steps]")
    .evaluate((steps) => steps.scrollIntoView({ block: "start" }));
  await capture(page, "goes-on-3-somebody-else");
  await signs("It is done");

  await expect(page.getByRole("region", { name: "Plan done", exact: true })).toBeVisible({
    timeout: 60_000,
  });
  await capture(page, "goes-on-4-end");
  // What was answered says about what, for whoever reads it later.
  for (const told of ["Go ahead with step 2 · you chose it", "Step 3 is done · you said so"]) {
    await expect(page.getByText(told, { exact: true })).toBeVisible();
  }
  const differs = card.locator("[data-kind=differs]");
  await expect(differs).toContainText(OUTSIDE, { timeout: 60_000 });
  await expect(differs).toContainText(WHY);
  await differs.scrollIntoViewIfNeeded();
  await accessible(page);
  expect(await unreadable(page, ".plan-card")).toEqual([]);
  expect(await overflowOf(page)).toBeLessThanOrEqual(0);
  await capture(page, "goes-on-4-receipt");
});
