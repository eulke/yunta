// A person reads what a step did while the run comes back to it. The thread is the one the daemon's
// own suite records, given a visit at a time. How tall a row is, whether the browser paints it and
// when the browser scrolls by itself need a browser.
//
// Reached by: `web/src/features/runs/run-window.css`, `web/src/features/runs/useSteadyScroll.ts`,
// `web/src/features/runs/rowsKept.ts`, `web/src/features/runs/thread/`.

import fs from "node:fs";
import path from "node:path";
import { expect, type Locator, type Page, type WebSocketRoute } from "@playwright/test";
import {
  type RunThread,
  type RunView,
  SUBSCRIPTION_EVENT_METHOD,
  type ThreadEntry,
} from "../src/protocol/generated";
import { testOver } from "./ownDaemon";

const test = testOver({ config: "project: { base: main }\n", workflows: {} });
test.setTimeout(60_000);

const RECORDED = path.resolve(process.cwd(), "../crates/testkit/data/run_thread.json");
/** Tall enough for its middle to be many screens under its first line. */
const LINES = 400;
const REPORT = Array.from({ length: LINES }, (_, at) => `The report, line ${at + 1}`).join("\n");
/** A browser scrolls by whole pixels, and a row can stand between two. */
const ROUNDS_BY = 1;

interface Recorded {
  state: string;
  run: RunView;
  thread: RunThread;
  voice: Record<string, { body: unknown }[]>;
}

function repairedRun() {
  const states: Recorded[] = JSON.parse(fs.readFileSync(RECORDED, "utf8"));
  const repaired = states.find(({ state }) => state === "repaired");
  const [request, write, check] = repaired?.thread.entries ?? [];
  if (!repaired || !request || !write || check?.body.kind !== "step") {
    throw new Error("the recording has no run that a repair brought through");
  }
  const { body } = check;
  const [failed, ...after] = body.inside ?? [];
  if (failed?.body.kind !== "step") throw new Error("the recording has no visit that failed");
  const before = [{ ...failed, body: { ...failed.body, output: REPORT } }, ...after];
  /** The step at work at `visit`, with what ran before it inside, two rows for each visit. */
  const atWork = (visit: number): ThreadEntry => ({
    ...check,
    id: `step:check:${visit}`,
    body: {
      ...body,
      visit,
      state: { kind: "running" },
      ended_at: null,
      sign: { total: visit, title: `Visit ${visit}`, parts: [] },
      inside: before.slice(0, 2 * (visit - 1)),
    },
  });
  return { ...repaired, start: [request, write], before, atWork };
}

/** Shows the recorded run on `page`. The daemon of the walk answers for everything else. */
async function opens(page: Page, address: (path: string) => string) {
  const { run, thread, voice, start, before, atWork } = repairedRun();
  const [check, repair] = before as [ThreadEntry, ThreadEntry];
  const session = repair.body.kind === "step" ? (repair.body.sessions[0] ?? "") : "";
  const says = [{ ...voice[session]?.[0], text: REPORT }];
  let { revision } = run;
  let entries = [...start, check, repair];
  const now = () => ({ ...run, revision, status: "running", decisions: [] });
  let app: WebSocketRoute | undefined;
  await page.routeWebSocket(/\/ws/, (socket) => {
    const daemon = socket.connectToServer();
    socket.onMessage((message) => {
      if (String(message).includes(`run:${run.id}`)) app = socket;
      daemon.send(message);
    });
  });
  await page.route("**/rpc", async (route) => {
    const { id, method, params } = route.request().postDataJSON();
    const ofTheRun: Record<string, () => unknown> = {
      "run.get": now,
      "run.thread": () => ({ ...thread, revision, entries }),
      "run.voice": () => ({ items: params.session_id === session ? says : [], next_cursor: null }),
    };
    const answer = params?.run_id === run.id ? ofTheRun[method] : undefined;
    if (!answer) return route.fallback();
    await route.fulfill({ json: { jsonrpc: "2.0", id, result: answer() } });
  });
  await page.goto(address(`/runs/${run.id}`));
  await expect.poll(() => app !== undefined).toBe(true);
  return {
    /** The run comes back to the step, for the visit `number`. */
    comesBack(number: number) {
      revision += 1;
      entries = [...start, atWork(number)];
      const change = { run_id: run.id, revision, snapshot: now() };
      const params = { kind: "run_changed", topic: `run:${run.id}`, change };
      app?.send(JSON.stringify({ jsonrpc: "2.0", method: SUBSCRIPTION_EVENT_METHOD, params }));
    },
  };
}

const row = (page: Page, id: string) => page.locator(`[id="entry-${id}"]`);

/** Where the first line of `of` is on the screen, once the page is painted. */
const topOf = (of: Locator) =>
  of.evaluate(async (element) => {
    for (let frame = 0; frame < 3; frame += 1) await new Promise(requestAnimationFrame);
    return element.getBoundingClientRect().top;
  });

/** Whether the browser paints `of`, or keeps its room empty until it comes into sight. */
const isPainted = (of: Locator) =>
  of.evaluate((element) => element.checkVisibility({ contentVisibilityAuto: true }));

/** The person scrolls until the top of the thread shows `part` of the way down `of`. */
const readsFrom = (of: Locator, part: number) =>
  of.evaluate((element, part) => {
    const pane = element.closest(".run-scroll");
    const { top, height } = element.getBoundingClientRect();
    pane?.scrollBy(0, top + height * part - pane.getBoundingClientRect().top);
  }, part);

/** Opens the last row of the thread, which shows the whole report. */
async function opensTheReport(page: Page) {
  const repair = row(page, "step:fix:1");
  const line = repair.getByRole("button").first();
  await line.click();
  await expect(repair.getByText(`The report, line ${LINES}`)).toBeAttached();
  return { repair, line };
}

for (const { reader, hasFocus } of [
  { reader: "who opened it", hasFocus: true },
  { reader: "whose focus is nowhere", hasFocus: false },
]) {
  test(`leaves what is read in its place, painted, for a person ${reader}`, async ({
    page,
    yunta,
  }) => {
    await yunta.start();
    const { comesBack } = await opens(page, yunta.at);
    const { repair, line } = await opensTheReport(page);
    if (!hasFocus) await line.blur();
    await readsFrom(repair, 0.5);
    const before = await topOf(repair);

    for (const visit of [2, 3]) {
      comesBack(visit);
      await expect(row(page, `step:check:${visit}`)).toBeAttached();
      await expect(repair).toBeAttached();
      expect(Math.abs((await topOf(repair)) - before)).toBeLessThanOrEqual(ROUNDS_BY);
      expect(await isPainted(repair)).toBe(true);
      if (hasFocus) await expect(line).toBeFocused();
    }
    await expect(page.getByRole("button", { name: "2 new" })).toBeVisible();
  });
}

test("shows the visit that takes the rows a person had closed at the end", async ({
  page,
  yunta,
}) => {
  await yunta.start();
  const { comesBack } = await opens(page, yunta.at);
  const { repair, line } = await opensTheReport(page);
  // Its line stays under the hand that closes it, over the room that the report had.
  await readsFrom(repair, 0);
  await line.click();
  await line.blur();
  await topOf(repair);

  comesBack(2);
  await expect(row(page, "step:check:2")).toBeInViewport();
  await expect(repair).not.toBeAttached();
});
