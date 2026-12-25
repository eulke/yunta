import { execFileSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { basename, join } from "node:path";
import { expect, type Page, test } from "@playwright/test";
import { mintLocalOpenUrl } from "./daemon";
import { accessible, overflowOf, runWindow } from "./runWindow";

const BASE_URL = process.env.YUNTA_E2E_URL ?? "http://127.0.0.1:8787";
const AUTH_URL = process.env.YUNTA_E2E_AUTH_URL ?? "";
const BEARER_TOKEN = process.env.YUNTA_E2E_BEARER_TOKEN ?? "";
const SEEDED_RUN_ID = process.env.YUNTA_E2E_RUN_ID ?? "";
const SEEDED_DECISION_ID = process.env.YUNTA_E2E_DECISION_ID ?? "";
const SEEDED_PLACE = process.env.YUNTA_E2E_PLACE ?? "";
const SEEDED_LINES = process.env.YUNTA_E2E_LINES ?? "";
const STUDIO_WORKFLOW = process.env.YUNTA_E2E_STUDIO_WORKFLOW ?? "";
const SEEDED_WORKFLOW = process.env.YUNTA_E2E_WORKFLOW ?? "";
const CAP_WORKFLOW = process.env.YUNTA_E2E_CAP_WORKFLOW ?? "";
const YUNTA_E2E_BIN = process.env.YUNTA_E2E_BIN ?? "";
const YUNTA_E2E_SOCK = process.env.YUNTA_E2E_SOCK ?? "";
const YUNTA_E2E_HOME = process.env.YUNTA_E2E_HOME ?? "";
const YUNTA_E2E_REPO = process.env.YUNTA_E2E_REPO ?? "";
const TEST_PROVIDER = process.env.YUNTA_E2E_TEST_PROVIDER === "1";
const SCREENSHOT_DIR = process.env.YUNTA_E2E_SCREENSHOT_DIR ?? "";

async function maybeShot(page: Page, projectName: string, slug: string): Promise<void> {
  if (!SCREENSHOT_DIR) return;
  await page.screenshot({
    path: `${SCREENSHOT_DIR}/${projectName}-${slug}.png`,
    fullPage: false,
    animations: "disabled",
  });
}

async function rpcCall<T>(method: string, params: Record<string, unknown>): Promise<T> {
  if (!BEARER_TOKEN) {
    throw new Error("YUNTA_E2E_BEARER_TOKEN is required for live RPC setup");
  }
  const resp = await fetch(`${BASE_URL}/rpc`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${BEARER_TOKEN}`,
    },
    body: JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method,
      params,
    }),
  });
  const body = (await resp.json()) as { result?: T; error?: unknown };
  if (!body.result) {
    throw new Error(`${method} failed: ${JSON.stringify(body)}`);
  }
  return body.result;
}

async function mintFreshWebToken(name = "e2e-person"): Promise<string> {
  const res = await rpcCall<{ token: string }>("token.create", {
    name,
    role: "admin",
    purpose: "gate_link",
  });
  return res.token;
}

async function runsOf(workflow: string) {
  const page = await rpcCall<{ items: { id: string; workflow: string }[] }>("run.list", {
    all: true,
  });
  return page.items.filter((run) => run.workflow === workflow).map((run) => run.id);
}

/** Commits a file to the repository the daemon runs workflows of. */
function commitToRepo(name: string, contents: string) {
  writeFileSync(join(YUNTA_E2E_REPO, name), contents);
  const git = (...args: string[]) => execFileSync("git", ["-C", YUNTA_E2E_REPO, ...args]);
  git("add", "--", name);
  git("commit", "-qm", `Add ${name}`, "--", name);
}

/** Opens the New run screen from the header and picks `workflow` in it. */
async function newRunOf(page: Page, workflow: string) {
  await page.getByRole("link", { name: "New run", exact: true }).click();
  await page.getByRole("button", { name: /^Workflow: / }).click();
  await page.getByRole("combobox", { name: "Find a workflow" }).fill(workflow);
  await page.getByRole("option", { name: new RegExp(`^${workflow}\\b`) }).click();
  await expect(page.getByRole("button", { name: `Workflow: ${workflow}` })).toBeVisible();
}

test.describe("Live Yunta Web Workspace", () => {
  test("unauthenticated browser sees Session Required recovery screen with zero CSP errors", async ({
    page,
  }) => {
    test.skip(!BEARER_TOKEN && !AUTH_URL, "Requires live yunta daemon E2E environment");

    const consoleErrors: string[] = [];
    const pageErrors: string[] = [];
    const externalHosts: string[] = [];
    const allowedOrigin = new URL(BASE_URL).origin;

    page.on("console", (msg) => {
      if (msg.type() === "error" && !msg.text().includes("401")) {
        consoleErrors.push(msg.text());
      }
    });
    page.on("pageerror", (err) => pageErrors.push(err.message));
    page.on("request", (req) => {
      const origin = new URL(req.url()).origin;
      if (origin !== allowedOrigin && !req.url().startsWith("data:")) {
        externalHosts.push(req.url());
      }
    });

    await page.goto(`${BASE_URL}/today`, { waitUntil: "domcontentloaded" });
    await expect(page.getByRole("heading", { name: "Sign in to continue" })).toBeVisible({
      timeout: 10_000,
    });
    expect(consoleErrors).toEqual([]);
    expect(pageErrors).toEqual([]);
    expect(externalHosts).toEqual([]);
  });

  test("redeems GateLink preserving ?place=&lines=, renders workspace, Health, Knowledge, and Settings with zero overflow", async ({
    page,
  }, testInfo) => {
    test.skip(!BEARER_TOKEN && !AUTH_URL, "Requires live yunta daemon E2E environment");

    const consoleErrors: string[] = [];
    const pageErrors: string[] = [];
    const cspViolations: string[] = [];
    const externalRequests: string[] = [];
    const allowedOrigin = new URL(BASE_URL).origin;

    await page.exposeFunction("__recordCspViolation", (entry: string) => {
      cspViolations.push(entry);
    });
    await page.addInitScript(() => {
      document.addEventListener("securitypolicyviolation", (ev) => {
        const fn = (window as unknown as { __recordCspViolation?: (entry: string) => void })
          .__recordCspViolation;
        fn?.(`${ev.violatedDirective}:${ev.blockedURI}`);
      });
    });

    page.on("console", (msg) => {
      if (msg.type() === "error") consoleErrors.push(msg.text());
    });
    page.on("pageerror", (err) => pageErrors.push(err.message));
    page.on("request", (req) => {
      const origin = new URL(req.url()).origin;
      if (origin !== allowedOrigin && !req.url().startsWith("data:")) {
        externalRequests.push(req.url());
      }
    });

    let entryUrl = AUTH_URL;
    if (BEARER_TOKEN) {
      const tok = await mintFreshWebToken();
      if (SEEDED_RUN_ID && SEEDED_DECISION_ID) {
        const qs = new URLSearchParams({ t: tok });
        if (SEEDED_PLACE) qs.set("place", SEEDED_PLACE);
        if (SEEDED_LINES) qs.set("lines", SEEDED_LINES);
        entryUrl = `${BASE_URL}/runs/${SEEDED_RUN_ID}/decisions/${SEEDED_DECISION_ID}?${qs.toString()}`;
      } else {
        entryUrl = `${BASE_URL}/today?t=${encodeURIComponent(tok)}`;
      }
    }

    await page.goto(entryUrl, { waitUntil: "networkidle" });

    const brand = page.getByRole("link", { name: "Yunta", exact: true }).getByRole("img");
    await expect(brand).toBeVisible();
    await brand.evaluate((image) => (image as HTMLImageElement).decode());

    // Token query param MUST be stripped after 303 redirect.
    const landedUrl = new URL(page.url());
    expect(landedUrl.searchParams.has("t")).toBe(false);
    expect(landedUrl.searchParams.has("token")).toBe(false);

    if (SEEDED_RUN_ID && SEEDED_DECISION_ID) {
      if (SEEDED_PLACE) {
        expect(landedUrl.searchParams.get("place")).toBe(SEEDED_PLACE);
      }
      if (SEEDED_LINES) {
        expect(landedUrl.searchParams.get("lines")).toBe(SEEDED_LINES);
      }
      const { box, thread, evidence, confirmation, uncover } = runWindow(page);
      await expect(evidence.getByRole("heading", { level: 2 })).toHaveText(SEEDED_PLACE.slice(5));
      if ((page.viewportSize()?.width ?? 0) >= 900) {
        const [reading, beside] = [await thread.boundingBox(), await evidence.boundingBox()];
        expect(beside?.x).toBeGreaterThanOrEqual((reading?.x ?? 0) + (reading?.width ?? 0) - 1);
        expect(beside?.height).toBeGreaterThan(300);
      }
      await maybeShot(page, testInfo.project.name, "run-window");

      // A reload opens the same place and the same lines.
      await page.reload({ waitUntil: "networkidle" });
      const reloadedUrl = new URL(page.url());
      if (SEEDED_PLACE) {
        expect(reloadedUrl.searchParams.get("place")).toBe(SEEDED_PLACE);
      }
      if (SEEDED_LINES) {
        expect(reloadedUrl.searchParams.get("lines")).toBe(SEEDED_LINES);
      }
      await expect(evidence).toBeVisible();
      expect(await overflowOf(page)).toBeLessThanOrEqual(1);

      // The question and its answers are on screen whole, with nothing to scroll to.
      await uncover();
      await expect(
        box.getByRole("heading", { name: "Approve the retry delay change?" }),
      ).toBeInViewport({ ratio: 1 });
      const approve = box.getByRole("button", { name: "Approve" });
      await expect(approve).toBeInViewport({ ratio: 1 });

      // What the answer does comes before the signature, which nobody gives by accident.
      await approve.click();
      await expect(confirmation.getByRole("heading")).toHaveText("Confirm: Approve");
      await expect(confirmation).toBeFocused();
      await maybeShot(page, testInfo.project.name, "run-window-confirm");
      await confirmation.getByRole("button", { name: "Back" }).click();
      await expect(confirmation).toHaveCount(0);
      expect(await overflowOf(page)).toBeLessThanOrEqual(1);
    }

    await page.goto(`${BASE_URL}/today`, { waitUntil: "networkidle" });
    await expect(page).toHaveURL(/\/inbox/);
    await expect(page.getByRole("heading", { level: 1 })).toBeVisible();
    await maybeShot(page, testInfo.project.name, "inbox");
    const overflowInbox = await page.evaluate(
      () => document.documentElement.scrollWidth - window.innerWidth,
    );
    expect(overflowInbox).toBeLessThanOrEqual(1);
    if (SEEDED_RUN_ID && SEEDED_DECISION_ID) {
      const shortcuts = page.getByRole("complementary", { name: "Workspace shortcuts" });
      await expect(shortcuts.getByRole("button", { name: /Workflow Studio/ })).toHaveCount(0);
      await expect(shortcuts.getByRole("link", { name: /Workflows/ })).toHaveAttribute(
        "href",
        "/editor",
      );
    }

    // Work
    await page.goto(`${BASE_URL}/work`, { waitUntil: "networkidle" });
    await expect(page.getByRole("heading", { name: "Runs", exact: true })).toBeVisible();
    await expect(page.getByRole("tab", { name: "Merge Queue" })).toHaveCount(0);
    await maybeShot(page, testInfo.project.name, "work");
    const overflowWork = await page.evaluate(
      () => document.documentElement.scrollWidth - window.innerWidth,
    );
    expect(overflowWork).toBeLessThanOrEqual(1);
    const filters = page.getByRole("group", { name: "Status filter" });
    for (const [name, status] of [
      ["Running", "running"],
      ["History", "finished"],
    ] as const) {
      await filters.getByRole("button", { name, exact: true }).click();
      await expect(filters.getByRole("button", { name, exact: true })).toHaveAttribute(
        "aria-pressed",
        "true",
      );
      await expect.poll(() => new URL(page.url()).searchParams.get("status")).toBe(status);
    }

    // Health (lazy ECharts + accessible table toggle + range filter)
    await page.goto(`${BASE_URL}/health?range=30d`, { waitUntil: "networkidle" });
    await expect(page.getByRole("heading", { name: "Health" })).toBeVisible();
    await expect(page.getByText(/n =/i).first()).toBeVisible();
    await maybeShot(page, testInfo.project.name, "health");
    await page.getByRole("button", { name: "View as table" }).click();
    await expect(page.getByRole("table").first()).toBeVisible();
    await page.getByRole("button", { name: "7d" }).click();
    expect(new URL(page.url()).searchParams.get("range")).toBe("7d");
    const overflowHealth = await page.evaluate(
      () => document.documentElement.scrollWidth - window.innerWidth,
    );
    expect(overflowHealth).toBeLessThanOrEqual(1);

    // Knowledge (Sources, Search, Learning proposals)
    await page.goto(`${BASE_URL}/knowledge`, { waitUntil: "networkidle" });
    await expect(page.getByRole("heading", { name: "Knowledge", exact: true })).toBeVisible();
    await page.getByRole("tab", { name: /learning proposals/i }).click();
    expect(new URL(page.url()).searchParams.get("tab")).toBe("proposals");
    await maybeShot(page, testInfo.project.name, "knowledge");

    // Verify browser Back/Forward history navigation preserves authorized query params cleanly.
    if (SEEDED_RUN_ID && SEEDED_DECISION_ID && SEEDED_PLACE) {
      await page.goto(
        `${BASE_URL}/runs/${SEEDED_RUN_ID}/decisions/${SEEDED_DECISION_ID}?place=${encodeURIComponent(SEEDED_PLACE)}${SEEDED_LINES ? `&lines=${encodeURIComponent(SEEDED_LINES)}` : ""}`,
        { waitUntil: "networkidle" },
      );
      await page.goto(`${BASE_URL}/today`, { waitUntil: "networkidle" });
      await page.goBack({ waitUntil: "networkidle" });
      const backUrl = new URL(page.url());
      expect(backUrl.searchParams.get("place")).toBe(SEEDED_PLACE);
      if (SEEDED_LINES) {
        expect(backUrl.searchParams.get("lines")).toBe(SEEDED_LINES);
      }
    }

    // Command palette on desktop
    if (testInfo.project.name === "chromium-desktop") {
      await page.keyboard.press("Control+k");
      const paletteInput = page
        .getByRole("dialog", { name: "Command palette" })
        .getByRole("combobox");
      await expect(paletteInput).toBeVisible();
      await paletteInput.fill("Daemon");
      await page.keyboard.press("Enter");
      await expect(page.getByRole("heading", { name: "Daemon" })).toBeVisible();
    }

    // Settings (3 scopes: Person theme switch, Project CAS YAML diff preview, Organization ceilings)
    await page.goto(`${BASE_URL}/settings/person`, { waitUntil: "networkidle" });
    await page.getByText("Connection and access", { exact: true }).click();
    await expect(page.getByRole("link", { name: "Workspace permissions" })).toBeVisible();
    await page.getByText("Appearance & preferences", { exact: true }).click();
    await page.getByLabel("Theme", { exact: true }).selectOption("dark");
    await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
    if (testInfo.project.name === "chromium-desktop") {
      await page.evaluate(
        () =>
          new Promise<void>((r) => requestAnimationFrame(() => requestAnimationFrame(() => r()))),
      );
      await maybeShot(page, testInfo.project.name, "settings-person-dark");
    }
    await page.getByLabel("Theme", { exact: true }).selectOption("light");
    await expect(page.locator("html")).toHaveAttribute("data-theme", "light");

    await page.goto(`${BASE_URL}/settings/project`, { waitUntil: "networkidle" });
    await expect(page.getByRole("heading", { name: /project settings/i })).toBeVisible();
    await maybeShot(page, testInfo.project.name, "settings-project");

    await page.goto(`${BASE_URL}/settings/organization`, { waitUntil: "networkidle" });
    await expect(
      page.getByRole("heading", { name: /organization policy ceilings/i }),
    ).toBeVisible();

    expect(consoleErrors).toEqual([]);
    expect(pageErrors).toEqual([]);
    expect(cspViolations).toEqual([]);
    expect(externalRequests).toEqual([]);
  });

  test("navigation keeps Runs, Delivery and the workflow catalog distinct", async ({
    page,
  }, info) => {
    test.skip(!BEARER_TOKEN || !STUDIO_WORKFLOW, "Requires the seeded workflow catalog");
    await page.goto(`${BASE_URL}/work?t=${encodeURIComponent(await mintFreshWebToken())}`);
    await expect(page.getByRole("heading", { name: "Runs", exact: true })).toBeVisible();
    const compact = (page.viewportSize()?.width ?? 0) < 1024;
    const nav = page.getByRole("navigation", { name: compact ? "Mobile navigation" : "Primary" });
    const more = page.getByRole("button", { name: /^More( destinations)?$/ });
    await expect(more).toHaveCount(1);
    await expect(nav.getByRole("button", { name: /Studio/ })).toHaveCount(0);
    await more.click();
    await expect(page.getByRole("menuitem", { name: "Workspace overview" })).toBeVisible();
    await expect(page.getByRole("menuitem", { name: /Workflows|Studio/ })).toHaveCount(0);
    await expect(page.getByRole("menuitem", { name: "Health" })).toHaveCount(compact ? 1 : 0);
    await maybeShot(page, info.project.name, "menu");
    await page.keyboard.press("Escape");
    await expect(more).toBeFocused();
    await nav.getByRole("link", { name: "Delivery" }).click();
    await expect(page.getByRole("heading", { name: "Delivery" })).toBeVisible();
    await expect(page.getByRole("tab", { name: "Merge Queue" })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await page.getByRole("tab", { name: "Work items" }).click();
    await expect(nav.locator('[aria-current="page"]')).toHaveText("Delivery");
    await expect(page.getByRole("tab", { name: "Runs" })).toHaveCount(0);
    await page.getByRole("tab", { name: "Initiatives" }).click();
    await expect(page).toHaveURL(/tab=initiatives/);
    await expect(nav.locator('[aria-current="page"]')).toHaveText("Delivery");
    await nav.getByRole("link", { name: "Workflows" }).click();
    const filter = page.getByLabel("Find a workflow");
    await expect(page.getByRole("link", { name: "New run", exact: true })).toHaveCount(0);
    await filter.fill(STUDIO_WORKFLOW);
    await page.getByRole("link", { name: "Open in Studio", exact: true }).click();
    await expect(page.getByRole("heading", { name: STUDIO_WORKFLOW, exact: true })).toBeVisible();
    await expect(page.getByRole("button", { name: "Save", exact: true })).toBeVisible();
    await maybeShot(page, info.project.name, "studio-navigation");
    if (compact) {
      await more.click();
      await expect(page.getByRole("menuitem", { name: "Workflows", exact: true })).toHaveAttribute(
        "aria-current",
        "page",
      );
      await expect(page.getByRole("menuitem", { name: "Runs", exact: true })).toBeVisible();
      await expect(page.getByRole("menuitem", { name: "Health" })).toBeVisible();
      await page.keyboard.press("Escape");
    } else {
      await expect(nav.locator('[aria-current="page"]')).toHaveText("Workflows");
    }
    await page.getByRole("link", { name: "Back to workflows" }).click();
    await expect(filter).toHaveValue(STUDIO_WORKFLOW);
    await expect(
      page.getByRole("list", { name: "Workflows" }).getByRole("button", { pressed: true }),
    ).toBeFocused();
    await page.getByRole("button", { name: "Recent", exact: true }).click();
    await expect(page.getByRole("link", { name: "Open in Studio", exact: true })).toHaveAttribute(
      "href",
      /place=project/,
    );
    await expect
      .poll(() => page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth))
      .toBeLessThanOrEqual(1);
    await maybeShot(page, info.project.name, "workflows");
    await page.keyboard.press("Control+k");
    const command = page.getByRole("dialog", { name: "Command palette" });
    await command.getByRole("combobox").fill(STUDIO_WORKFLOW);
    await command.getByRole("option", { name: new RegExp(`${STUDIO_WORKFLOW}.*Project`) }).click();
    await expect(page).toHaveURL(/\/editor\/.+place=project/);
    await page.getByRole("link", { name: "Back to workflows" }).click();
    await nav.getByRole("link", { name: "Runs", exact: true }).click();
    await expect(nav.locator('[aria-current="page"]')).toHaveText("Runs");
    await expect(page.getByRole("tablist", { name: "Delivery" })).toHaveCount(0);
  });

  test("Workflow Studio edits canvas preserving YAML comments via domain-wasm and saves with CAS over local yunta open", async ({
    page,
  }, testInfo) => {
    test.skip(
      !YUNTA_E2E_SOCK || !STUDIO_WORKFLOW || testInfo.project.name !== "chromium-desktop",
      "Desktop Workflow Studio live mutation test over local yunta open loopback",
    );

    const consoleErrors: string[] = [];
    const pageErrors: string[] = [];
    page.on("console", (msg) => {
      if (msg.type() === "error") consoleErrors.push(msg.text());
    });
    page.on("pageerror", (err) => pageErrors.push(err.message));

    // Redeem the real single-use `yunta open` local loopback token first (sets HttpOnly cookie).
    const link = mintLocalOpenUrl({
      repoDir: YUNTA_E2E_REPO,
      homeDir: YUNTA_E2E_HOME,
      sockPath: YUNTA_E2E_SOCK,
    });
    await page.goto(link, { waitUntil: "networkidle" });
    const localOrigin = new URL(page.url()).origin;
    expect(new URL(page.url()).searchParams.has("t")).toBe(false);

    await page.goto(`${localOrigin}/editor/${STUDIO_WORKFLOW}`, {
      waitUntil: "networkidle",
    });

    await expect(page.getByRole("heading", { name: STUDIO_WORKFLOW })).toBeVisible({
      timeout: 15_000,
    });
    // Wait for domain-wasm to load, nodes to measure, and initial fitView to settle inside canvas.
    await expect(page.getByText("Valid")).toBeVisible({ timeout: 15_000 });
    await expect(page.locator(".react-flow__node").first()).toBeVisible({ timeout: 10_000 });
    await expect
      .poll(
        async () => {
          const rfBox = await page.locator(".react-flow").boundingBox();
          const prepBox = await page.locator('.react-flow__node[data-id="prepare"]').boundingBox();
          const shipBox = await page.locator('.react-flow__node[data-id="ship"]').boundingBox();
          if (!rfBox || !prepBox || !shipBox) return false;
          return prepBox.x >= rfBox.x - 2 && shipBox.x + shipBox.width <= rfBox.x + rfBox.width + 2;
        },
        { timeout: 10_000 },
      )
      .toBe(true);
    await maybeShot(page, testInfo.project.name, "studio");

    // Add a new gate node via the Studio toolbar popover -> lossless WorkflowEdit!
    await page.getByRole("button", { name: "Add node" }).click();
    await page.getByLabel("New node id").fill("studio-check");
    await page.getByRole("button", { name: /^Gate/i }).click();
    await page.getByRole("button", { name: /insert gate node/i }).click();

    // Switch inspector to YAML tab and verify both original comment AND new node are present!
    await page.getByRole("tab", { name: "YAML" }).click();
    const yamlRegion = page.getByRole("region", { name: "Workflow YAML editor" });
    await expect(yamlRegion).toContainText("# e2e-preserve-comment");
    await expect(yamlRegion).toContainText("studio-check:");

    // Save with CAS -> verify success notice, reload, and verify comment & node survived!
    await page.getByRole("button", { name: "Save" }).click();
    await expect(page.getByRole("status").filter({ hasText: /saved/i })).toBeVisible({
      timeout: 10_000,
    });

    await page.reload({ waitUntil: "networkidle" });
    await page.getByRole("tab", { name: "YAML" }).click();
    await expect(page.getByRole("region", { name: "Workflow YAML editor" })).toContainText(
      "# e2e-preserve-comment",
    );
    await expect(page.getByRole("region", { name: "Workflow YAML editor" })).toContainText(
      "studio-check:",
    );

    expect(consoleErrors).toEqual([]);
    expect(pageErrors).toEqual([]);
  });

  test("the first press of Start run opens the run, straight from the text", async ({
    page,
  }, info) => {
    test.skip(!BEARER_TOKEN || !YUNTA_E2E_REPO, "Requires a seeded daemon");
    const workflow = `first-press-${info.project.name}`;
    commitToRepo(
      `.yunta/workflows/${workflow}.yaml`,
      `version: 1
inputs:
  request: { type: text, description: What to look at }
defaults:
  on_failure: { "*": ask }
nodes:
  look:
    kind: gate
    ask: always
    options:
      - { id: ok, label: Accept }
`,
    );
    const token = await mintFreshWebToken();
    await page.goto(`${BASE_URL}/inbox?t=${encodeURIComponent(token)}`, {
      waitUntil: "networkidle",
    });
    await newRunOf(page, workflow);
    const title = `New run in ${basename(YUNTA_E2E_REPO)} from main`;
    await expect(page.getByRole("heading", { name: title, exact: true })).toBeVisible();
    const text = page.getByRole("textbox", { name: "Request" });
    await expect(text).toBeFocused();
    await expect(page.getByRole("list", { name: "Steps" })).toContainText("look");

    // Real keys and a real press, with nothing awaited between the last letter and the press.
    const start = page.getByRole("button", { name: "Start run", exact: true });
    const box = await start.boundingBox();
    if (!box) throw new Error("the start is not on screen");
    const [x, y] = [box.x + box.width / 2, box.y + box.height / 2];
    await page.keyboard.type("Check the introduction");
    const sent: string[] = [];
    page.on("request", (request) => {
      const method = /"method":"(run\.(?:preflight|start))"/.exec(request.postData() ?? "")?.[1];
      if (method) sent.push(method);
    });
    if (info.project.use.hasTouch) {
      await page.touchscreen.tap(x, y);
    } else {
      await page.mouse.move(x, y);
      await page.mouse.down();
      await page.mouse.up();
    }
    await page.waitForURL(/\/runs\/[a-z0-9]+/i);
    expect(sent).toEqual(["run.start"]);
    const run_id = new URL(page.url()).pathname.split("/")[2] ?? "";
    expect(await runsOf(workflow)).toEqual([run_id]);
    const run = await rpcCall<{ request: string }>("run.get", { run_id });
    expect(run.request).toBe("Check the introduction");
    await expect(page.getByRole("list", { name: "Steps" }).getByText("look")).toBeVisible();
    await maybeShot(page, info.project.name, "first-press");
  });

  test("leave a start to settle what stops it, and come back to the same request", async ({
    page,
  }, testInfo) => {
    test.skip(!BEARER_TOKEN || !YUNTA_E2E_REPO, "Requires a seeded daemon");
    // Only the settings can give this workflow the runner it names.
    const workflow = `settle-${testInfo.project.name}`;
    const runner = `writer-${testInfo.project.name}`;
    commitToRepo(
      `.yunta/workflows/${workflow}.yaml`,
      `version: 1
defaults:
  runner: ${runner}
  on_failure: { "*": ask }
nodes:
  write:
    kind: agent
    prompt: Summarize the repository
    outputs:
      summary: text
`,
    );
    const token = await mintFreshWebToken();
    await page.goto(`${BASE_URL}/inbox?t=${encodeURIComponent(token)}`, {
      waitUntil: "networkidle",
    });
    await newRunOf(page, workflow);
    const stops = page.getByRole("alert").filter({ hasText: runner });
    await expect(stops).toBeVisible();
    await page.getByRole("button", { name: "Add a note for the agents" }).click();
    const note = page.getByRole("textbox", { name: "Note for the agents" });
    await note.fill("Keep my pending request");
    await maybeShot(page, testInfo.project.name, "start-withheld");
    await page.getByRole("button", { name: "Start run", exact: true }).click();
    // The first way out is another model for this run while the machine has one to give.
    await expect(stops.getByRole("button").first()).toBeFocused();
    expect(await runsOf(workflow)).toEqual([]);
    await page.getByRole("button", { name: "Open Project Settings" }).click();

    await expect(page.getByText(`Setup paused · ${workflow}`)).toBeVisible();
    const back = page.getByRole("button", { name: "Recheck and continue" });
    await expect(back).toBeInViewport();
    await page.getByLabel("Search settings", { exact: true }).fill("builder");
    await page.getByRole("button", { name: "Add runner", exact: true }).click();
    const add = page.getByRole("dialog", { name: "Add runner", exact: true });
    await add.getByLabel("Name", { exact: true }).fill(runner);
    await add.getByRole("combobox", { name: "Provider", exact: true }).selectOption("codex");
    await add.getByRole("button", { name: "Add to draft" }).click();
    await expect(back).toBeDisabled();
    await maybeShot(page, testInfo.project.name, "settings-runners");
    await page.getByRole("button", { name: "Save", exact: true }).click();
    await expect(page.getByText("Configuration saved.", { exact: true })).toBeVisible();
    await expect(back).toBeInViewport();
    await back.click();

    await expect(page.getByRole("button", { name: `Workflow: ${workflow}` })).toBeVisible();
    await expect(note).toHaveValue("Keep my pending request");
    await expect(stops).toHaveCount(0);
    await expect(back).toHaveCount(0);
    expect(await runsOf(workflow)).toEqual([]);
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth),
    ).toBeLessThanOrEqual(1);
  });

  test("configure a runner, start with its model and preserve the workflow default", async ({
    page,
  }, testInfo) => {
    test.skip(!TEST_PROVIDER || !BEARER_TOKEN || !YUNTA_E2E_REPO, "Requires --with-test-provider");
    const initialRuns = await runsOf("e2e-provider");
    const read = (file: string) => readFileSync(join(YUNTA_E2E_REPO, ".yunta", file), "utf8");
    const workflow = read("workflows/e2e-provider.yaml");
    const token = await mintFreshWebToken();
    await page.goto(`${BASE_URL}/settings/project?t=${encodeURIComponent(token)}`, {
      waitUntil: "networkidle",
    });
    const search = page.getByLabel("Search settings", { exact: true });
    await search.fill("builder");
    await page.getByRole("button", { name: "Add runner", exact: true }).click();
    const add = page.getByRole("dialog", { name: "Add runner", exact: true });
    const runner = `backup-${testInfo.project.name}`;
    await add.getByLabel("Name", { exact: true }).fill(runner);
    await add.getByRole("combobox", { name: "Provider", exact: true }).selectOption("codex");
    await add.getByLabel("Model (optional)").fill("gpt-5.3-codex");
    await add.getByRole("button", { name: "Add to draft" }).click();
    await expect(search).toHaveValue("");
    const created = page.getByRole("button", { name: new RegExp(`^${runner}.*codex`) });
    await expect(created).toBeFocused();
    await expect(created).toBeInViewport();
    await page.getByRole("button", { name: "Save", exact: true }).click();
    await expect(page.getByText("Configuration saved.", { exact: true })).toBeVisible();
    const saved = read("config.yaml");
    expect(saved).toContain(runner);

    await newRunOf(page, "e2e-provider");
    const stops = page.getByRole("alert").filter({ hasText: "Claude Code is not available here." });
    await expect(stops).toBeVisible();
    await page.getByRole("button", { name: "Model: sonnet" }).click();
    const models = page.getByRole("dialog");
    await expect(models.getByRole("radio", { name: /^sonnet/ })).toHaveAttribute(
      "aria-checked",
      "true",
    );
    await models
      .getByRole("radio", { name: /^gpt-5\.3-codex/ })
      .first()
      .click();
    await expect(page.getByRole("button", { name: "Model: gpt-5.3-codex" })).toBeVisible();
    await expect(stops).toHaveCount(0);
    expect(await runsOf("e2e-provider")).toEqual(initialRuns);
    await maybeShot(page, testInfo.project.name, "alternate-ready");
    await page.getByRole("button", { name: "Start run", exact: true }).click();
    await page.waitForURL(/\/runs\/[a-z0-9]+/i);
    const run_id = new URL(page.url()).pathname.split("/")[2];
    await expect
      .poll(async () => (await rpcCall<{ status: string }>("run.get", { run_id })).status, {
        timeout: 15_000,
      })
      .toBe("finished");
    expect((await runsOf("e2e-provider")).filter((id) => !initialRuns.includes(id))).toEqual([
      run_id,
    ]);
    const events = await rpcCall<{
      items: { body: { kind: string; provider?: string; requested_model?: string } }[];
    }>("run.events", { run_id });
    const sessions = events.items
      .map((event) => event.body)
      .filter((body) => body.kind === "session_opened");
    expect(sessions).toMatchObject([{ provider: "codex", requested_model: "gpt-5.3-codex" }]);
    expect(JSON.stringify(events.items)).toContain("Summary from the configured runner");
    expect(read("config.yaml")).toBe(saved);
    expect(read("workflows/e2e-provider.yaml")).toBe(workflow);
    const preview = await rpcCall<{ execution: { steps: { runners: string[] }[] }; ok: boolean }>(
      "run.preflight",
      { workflow: "e2e-provider" },
    );
    expect(preview.execution.steps[0]?.runners).toEqual(["builder"]);
    expect(preview.ok).toBe(false);
  });

  test("Settings project CAS save persists fields and Advanced YAML together across reload", async ({
    page,
  }, testInfo) => {
    test.skip(!BEARER_TOKEN || !YUNTA_E2E_REPO, "Settings CAS live mutation test");

    const consoleErrors: string[] = [];
    const pageErrors: string[] = [];
    page.on("console", (msg) => {
      if (msg.type() === "error") consoleErrors.push(msg.text());
    });
    page.on("pageerror", (err) => pageErrors.push(err.message));

    const tok = await mintFreshWebToken();
    await page.goto(`${BASE_URL}/settings/project?t=${encodeURIComponent(tok)}`, {
      waitUntil: "networkidle",
    });

    await page.getByRole("button", { name: "Advanced YAML" }).click();
    const editor = page.getByLabel("project configuration YAML");
    await expect(editor).toBeVisible();
    const current = await editor.inputValue();
    const marker = `# e2e-settings-cas-saved-${testInfo.project.name}`;
    const updated = `${current.trimEnd()}\n${marker}\n`;
    await editor.fill(updated);
    await page.getByRole("button", { name: "Fields", exact: true }).click();
    await expect(page.getByLabel("Configuration category")).toBeAttached();
    if (await page.getByLabel("Configuration category").isVisible())
      await page.getByLabel("Configuration category").selectOption("Workspace");
    else await page.getByRole("button", { name: "Workspace", exact: true }).click();
    const template = `yunta/${"$"}{workflow.name}/${"$"}{run.short_id}`;
    await page.getByLabel("Branch template", { exact: true }).fill(template);
    await expect(page.getByText("Resolved branch", { exact: true })).toBeVisible();
    await maybeShot(page, testInfo.project.name, "workspace-naming");

    await page.getByRole("button", { name: "Preview diff" }).click();
    const review = page.getByRole("dialog", { name: "Diff preview before save" });
    await expect(review.getByText(marker).first()).toBeVisible();
    await review.getByRole("button", { name: "Save", exact: true }).click();
    await expect(page.getByRole("status").filter({ hasText: /configuration saved/i })).toBeVisible({
      timeout: 10_000,
    });

    await page.reload({ waitUntil: "networkidle" });
    await expect(page.getByLabel("Configuration category")).toBeAttached();
    if (await page.getByLabel("Configuration category").isVisible())
      await page.getByLabel("Configuration category").selectOption("Workspace");
    else await page.getByRole("button", { name: "Workspace", exact: true }).click();
    await expect(page.getByLabel("Branch template", { exact: true })).toHaveValue(template);
    await page.getByRole("button", { name: "Advanced YAML" }).click();
    await expect(page.getByLabel("project configuration YAML")).toHaveValue(
      /# e2e-settings-cas-saved/,
    );

    expect(consoleErrors).toEqual([]);
    expect(pageErrors).toEqual([]);
  });

  test("quotes a line of the change, keeps the note over a reload and answers with it", async ({
    page,
  }) => {
    test.skip(
      !BEARER_TOKEN || !SEEDED_WORKFLOW,
      "Requires live yunta daemon E2E environment with YUNTA_E2E_WORKFLOW",
    );

    const consoleErrors: string[] = [];
    const pageErrors: string[] = [];
    page.on("console", (msg) => {
      if (msg.type() === "error") consoleErrors.push(msg.text());
    });
    page.on("pageerror", (err) => pageErrors.push(err.message));

    const started = await rpcCall<{ id: string }>("run.start", {
      workflow: SEEDED_WORKFLOW,
      request: "E2E live decision mutation",
      ask_always: true,
    });
    const { box, thread, text, evidence, asks, confirmation, uncover } = runWindow(page);
    const token = await mintFreshWebToken();
    await page.goto(`${BASE_URL}/runs/${started.id}?t=${encodeURIComponent(token)}`, {
      waitUntil: "networkidle",
    });

    // From the card in the thread to the line, and from the line to the box.
    await thread.getByRole("button", { name: /app\.rs/ }).click();
    await evidence.getByRole("button", { name: "Added line 2" }).click();
    await evidence.getByRole("button", { name: "Quote in note" }).last().click();
    const note = "Name this limit.";
    await expect(box.getByText("app.rs:2")).toBeVisible();
    await text.fill(note);
    await box.getByRole("button", { name: "Keep note" }).click();
    await expect(box.getByText(note)).toBeVisible();
    await expect(text).toHaveValue("");

    await page.reload({ waitUntil: "networkidle" });
    await expect(box.getByText(note)).toBeVisible();

    // What it says goes with the answer, and the confirmation says where it lands.
    const sign = await asks("Approve");
    await expect(confirmation.getByText(note)).toBeVisible();
    await sign.click();
    await uncover();
    await expect(thread.getByText(note)).toBeVisible();
    await expect(thread.getByText("You chose Approve")).toBeVisible();
    await expect(box.getByRole("heading", { name: "Confirm release handoff." })).toBeVisible();

    expect(consoleErrors).toEqual([]);
    expect(pageErrors).toEqual([]);
  });

  test("the first press in the box lands, straight from the text", async ({ page }, info) => {
    test.skip(!BEARER_TOKEN || !SEEDED_WORKFLOW, "Requires a seeded daemon");
    const { id } = await rpcCall<{ id: string }>("run.start", {
      workflow: SEEDED_WORKFLOW,
      request: "First press in the box",
      ask_always: true,
    });
    const token = await mintFreshWebToken();
    await page.goto(`${BASE_URL}/runs/${id}?t=${encodeURIComponent(token)}`, {
      waitUntil: "networkidle",
    });
    const { box, thread, text, evidence, confirmation } = runWindow(page);
    // Real keys and a real press, with nothing awaited between the last letter and the press.
    const typesAndPresses = async (words: string, button: string) => {
      await text.focus();
      await page.keyboard.type(words.slice(0, 1));
      const at = await box.getByRole("button", { name: button }).boundingBox();
      if (!at) throw new Error(`${button} is not on screen`);
      const [x, y] = [at.x + at.width / 2, at.y + at.height / 2];
      await page.keyboard.type(words.slice(1));
      if (info.project.use.hasTouch) await page.touchscreen.tap(x, y);
      else await page.mouse.click(x, y);
    };

    await thread.getByRole("button", { name: /app\.rs/ }).click();
    await evidence.getByRole("button", { name: "Added line 2" }).click();
    await evidence.getByRole("button", { name: "Quote in note" }).last().click();
    await typesAndPresses("Name this limit.", "Keep note");
    await expect(box.getByText("Name this limit.")).toBeVisible();
    await expect(text).toHaveValue("");

    await typesAndPresses("Say it in seconds.", "Request adjustment with this note");
    await expect(confirmation.getByRole("heading")).toHaveText("Confirm: Request adjustment");
    await expect(confirmation.getByText("Say it in seconds.")).toBeVisible();
    const run = await rpcCall<{ decisions: { open: boolean }[] }>("run.get", { run_id: id });
    expect(run.decisions.map(({ open }) => open)).toEqual([true]);
  });

  test("can be read and used by everybody, whatever is open in it", async ({ page }) => {
    test.skip(!BEARER_TOKEN || !SEEDED_RUN_ID, "Requires a seeded daemon");
    const { box, thread, evidence, chat, uncover } = runWindow(page);
    const surfaces = new Set<string>();
    for (const colorScheme of ["light", "dark"] as const) {
      await page.emulateMedia({ colorScheme });
      const token = await mintFreshWebToken();
      await page.goto(`${BASE_URL}/runs/${SEEDED_RUN_ID}?t=${encodeURIComponent(token)}`, {
        waitUntil: "networkidle",
      });
      await expect(box.getByRole("button", { name: "Approve" })).toBeVisible();
      surfaces.add(await page.evaluate(() => getComputedStyle(document.body).backgroundColor));
      await accessible(page);

      await thread.getByRole("button", { name: /app\.rs/ }).click();
      await expect(evidence.getByRole("button", { name: "Added line 2" })).toBeVisible();
      await accessible(page);
      await uncover();

      await page.getByRole("button", { name: "Side chat" }).click();
      await expect(chat).toBeVisible();
      await accessible(page);
      expect(await overflowOf(page)).toBeLessThanOrEqual(1);
    }
    expect(surfaces.size).toBe(2);
  });

  test("asks about the run without touching it, and takes the words to the box", async ({
    page,
  }, info) => {
    test.skip(!TEST_PROVIDER || !SEEDED_WORKFLOW, "Requires --with-test-provider");
    const { id } = await rpcCall<{ id: string }>("run.start", {
      workflow: SEEDED_WORKFLOW,
      request: "A question on the side",
      ask_always: true,
    });
    const events = async () =>
      (await rpcCall<{ items: unknown[] }>("run.events", { run_id: id })).items;
    const before = await events();
    const token = await mintFreshWebToken();
    await page.goto(`${BASE_URL}/runs/${id}?t=${encodeURIComponent(token)}`, {
      waitUntil: "networkidle",
    });
    const { box, text, chat, uncover } = runWindow(page);
    await page.getByRole("button", { name: "Side chat" }).click();
    const question = chat.getByRole("textbox", { name: "Question about this run" });
    // Opened with a finger it covers nothing with a keyboard until the person touches the text.
    if (info.project.use.hasTouch) await question.tap();
    await expect(question).toBeFocused();
    await page.keyboard.type("Where is it?");
    await page.keyboard.press("Enter");
    await expect(chat.getByText("Where is it?")).toBeVisible();
    await expect(chat.locator(".run-prose")).toHaveText("It waits for you at review.");

    // It stays there for who asked, and nothing of it is in the run.
    await page.reload({ waitUntil: "networkidle" });
    if (!(await chat.isVisible())) await page.getByRole("button", { name: "Side chat" }).click();
    await expect(chat.locator(".run-prose")).toHaveText("It waits for you at review.");
    expect(await events()).toEqual(before);

    await chat.getByRole("button", { name: "Add to my note" }).click();
    await expect(text).toHaveValue("Name the limit.");
    await uncover();
    await expect(box.getByRole("button", { name: /with this note/ })).toBeVisible();
    expect(await events()).toEqual(before);
  });

  test("Health renders calm policy-disabled notice without charts when org policy disables metrics", async ({
    page,
  }, testInfo) => {
    test.skip(
      !BEARER_TOKEN || testInfo.project.name !== "chromium-desktop",
      "Desktop Health policy_off verification",
    );

    const consoleErrors: string[] = [];
    const pageErrors: string[] = [];
    page.on("console", (msg) => {
      if (msg.type() === "error") consoleErrors.push(msg.text());
    });
    page.on("pageerror", (err) => pageErrors.push(err.message));

    const currentPolicy = await rpcCall<{
      policy: Record<string, unknown>;
    }>("policy.status", {});

    try {
      await rpcCall("policy.save", {
        policy: { ...currentPolicy.policy, metrics_allowed: false },
      });

      const tok = await mintFreshWebToken();
      await page.goto(`${BASE_URL}/health?t=${encodeURIComponent(tok)}`, {
        waitUntil: "networkidle",
      });

      await expect(page.getByText(/telemetry collection off/i)).toBeVisible({
        timeout: 10_000,
      });
      await expect(page.getByRole("img", { name: /chart/i })).toHaveCount(0);
      await expect(page.getByText("Flow", { exact: true })).toHaveCount(0);
      await maybeShot(page, testInfo.project.name, "health-policy-off");
    } finally {
      const afterPolicy = await rpcCall<{
        policy: Record<string, unknown>;
      }>("policy.status", {});
      await rpcCall("policy.save", {
        policy: { ...afterPolicy.policy, metrics_allowed: true },
      });
    }

    expect(consoleErrors).toEqual([]);
    expect(pageErrors).toEqual([]);
  });

  test("live Chromium decision flow matches CLI canonical EventLog byte-for-byte and syncs opened-places via GateLink", async ({
    page,
  }, testInfo) => {
    test.skip(
      !BEARER_TOKEN ||
        !SEEDED_WORKFLOW ||
        !YUNTA_E2E_BIN ||
        !YUNTA_E2E_SOCK ||
        testInfo.project.name !== "chromium-desktop",
      "Desktop Chromium vs CLI live daemon canonical EventLog parity test",
    );

    const consoleErrors: string[] = [];
    const pageErrors: string[] = [];
    page.on("console", (msg) => {
      if (msg.type() === "error") consoleErrors.push(msg.text());
    });
    page.on("pageerror", (err) => pageErrors.push(err.message));

    const parityReq = "Browser vs CLI canonical parity";
    const runWeb = await rpcCall<{
      id: string;
      decisions: Array<{ id: string; node: string; open: boolean }>;
    }>("run.start", { workflow: SEEDED_WORKFLOW, request: parityReq, ask_always: true });
    const runCli = await rpcCall<{
      id: string;
      decisions: Array<{ id: string; node: string; open: boolean }>;
    }>("run.start", { workflow: SEEDED_WORKFLOW, request: parityReq, ask_always: true });
    const webDec = runWeb.decisions.find((d) => d.open && d.node === "review");
    const cliDec = runCli.decisions.find((d) => d.open && d.node === "review");
    expect(webDec).toBeDefined();
    expect(cliDec).toBeDefined();
    if (!webDec || !cliDec) return;

    const decView = await rpcCall<{ diff_files?: Record<string, Array<[number, string]>> }>(
      "decision.get",
      { run_id: runWeb.id, decision_id: webDec.id },
    );
    const firstFile = Object.keys(decView.diff_files ?? {})[0];
    const firstLine = firstFile ? decView.diff_files?.[firstFile]?.[0]?.[0] : undefined;
    expect(firstFile).toBeTruthy();
    expect(firstLine).toBeDefined();
    if (!firstFile || firstLine === undefined) return;

    type RawEvent = {
      run: string;
      seq: number;
      at: unknown;
      actor: { kind: string; id: string; via: string; relayed_by?: string | null };
      body: Record<string, unknown>;
    };

    const noteText = "Canonical parity note";

    // 1. Drive the note + approval on Run B via the compiled `yunta` CLI binary first so we
    //    mint Run A's GateLink for the exact same person actor ID (zero actor identity masking!).
    execFileSync(
      YUNTA_E2E_BIN,
      [
        "--json",
        "decide",
        runCli.id,
        "approve",
        "--decision",
        cliDec.id,
        "--note",
        `${firstLine}-${firstLine}@changes:${firstFile}`,
        noteText,
      ],
      {
        cwd: YUNTA_E2E_REPO || undefined,
        env: {
          ...process.env,
          ...(YUNTA_E2E_HOME ? { HOME: YUNTA_E2E_HOME } : {}),
          YUNTA_SOCKET: YUNTA_E2E_SOCK,
        },
        stdio: "pipe",
      },
    );

    const cliEventsPage = await rpcCall<{ items: RawEvent[] }>("run.events", {
      run_id: runCli.id,
    });
    const cliEvents = cliEventsPage.items;
    const cliNoted = cliEvents.find((e) => e.body.kind === "decision_noted");
    const cliResolved = cliEvents.find((e) => e.body.kind === "decision_resolved");
    expect(cliNoted).toBeDefined();
    expect(cliResolved).toBeDefined();
    const cliActorId = cliNoted?.actor.id ?? "e2e-person";

    // 2. Redeem deep GateLink in real Chromium for the exact same actor ID, assert ?t= stripped +
    //    ?place=&lines= preserved, and verify browser-cookie `/internal/opened-places` returns `no-store`.
    const tok = await mintFreshWebToken(cliActorId);
    const deepPlace = `file:${firstFile}`;
    const gateUrl = `${BASE_URL}/runs/${runWeb.id}/decisions/${webDec.id}?t=${encodeURIComponent(tok)}&place=${encodeURIComponent(deepPlace)}&lines=${firstLine}`;
    await page.goto(gateUrl, { waitUntil: "networkidle" });
    const landed = new URL(page.url());
    expect(landed.searchParams.has("t")).toBe(false);
    expect(landed.searchParams.get("place")).toBe(deepPlace);
    expect(landed.searchParams.get("lines")).toBe(String(firstLine));

    await expect
      .poll(
        async () =>
          page.evaluate(async (decId) => {
            const resp = await fetch(
              `/internal/opened-places?decision_id=${encodeURIComponent(decId)}`,
              { credentials: "same-origin", cache: "no-store" },
            );
            const cc = resp.headers.get("cache-control") ?? "";
            const body = (await resp.json()) as { places?: string[] };
            return { ok: resp.ok, cc, places: body.places ?? [] };
          }, webDec.id),
        { timeout: 10_000 },
      )
      .toEqual(
        expect.objectContaining({
          ok: true,
          cc: expect.stringMatching(/no-store/i),
          places: expect.arrayContaining([deepPlace]),
        }),
      );

    // 3. Keep the note on the same line and approve in the window of the run.
    const { box, text, evidence, signs } = runWindow(page);
    await evidence.getByRole("button", { name: "Quote in note" }).last().click();
    await text.fill(noteText);
    await box.getByRole("button", { name: "Keep note" }).click();
    await expect(box.getByText(noteText)).toBeVisible();
    await signs("Approve");
    // The next gate comes to the same box.
    await expect(box.getByRole("heading", { name: "Confirm release handoff." })).toBeVisible({
      timeout: 10_000,
    });

    // 4. Fetch Run A `run.events` and verify canonicalized byte-for-byte JSON equality with
    //    Run B differing ONLY in `actor.via` (`web` vs `cli`), keeping `actor.kind`, `actor.id`,
    //    and `actor.relayed_by` strictly unmasked.
    const webEventsPage = await rpcCall<{ items: RawEvent[] }>("run.events", {
      run_id: runWeb.id,
    });
    const webEvents = webEventsPage.items;
    expect(webEvents.length).toBeGreaterThanOrEqual(5);

    const canonicalize = (events: RawEvent[]): string => {
      const tables = new Map<string, Map<string, string>>();
      const mapSlot = (prefix: string, raw: string): string => {
        let t = tables.get(prefix);
        if (!t) {
          t = new Map();
          tables.set(prefix, t);
        }
        const existing = t.get(raw);
        if (existing) return existing;
        const next = `<${prefix}_${t.size + 1}>`;
        t.set(raw, next);
        return next;
      };
      const rawRunIds: Array<[string, string]> = [];
      const scrubRun = (s: string): string => {
        let out = s;
        for (const [raw, ph] of rawRunIds) {
          out = out.replaceAll(raw, ph);
          if (raw.length >= 6) {
            const short = raw.slice(-6);
            out = out.replaceAll(short, ph).replaceAll(short.toLowerCase(), ph);
          }
        }
        return out;
      };
      const normalized = events.map((ev) => {
        const runPh = mapSlot("RUN", ev.run);
        if (!rawRunIds.some(([r]) => r === ev.run)) rawRunIds.push([ev.run, runPh]);
        const body: Record<string, unknown> = { ...ev.body };
        for (const k of ["decision"]) {
          if (typeof body[k] === "string") body[k] = mapSlot("DEC", body[k]);
        }
        for (const k of ["session", "parked_session"]) {
          if (typeof body[k] === "string") body[k] = mapSlot("SESS", body[k]);
        }
        if (typeof body.lease_id === "string") body.lease_id = mapSlot("LEASE", body.lease_id);
        if (typeof body.step === "string") body.step = mapSlot("STEP", body.step);
        for (const k of ["base_sha", "base_commit", "commit", "sha"]) {
          if (typeof body[k] === "string" && body[k].length > 0) {
            body[k] = mapSlot("COMMIT", body[k]);
          }
        }
        if (typeof body.tree === "string") {
          const scrubbed = scrubRun(body.tree);
          const base = scrubbed.split("/").pop() ?? "tree";
          body.tree = `${mapSlot("WORKTREE", scrubbed)}:${base}`;
        }
        for (const k of ["branch_name", "old_branch", "new_branch"]) {
          if (typeof body[k] === "string") body[k] = scrubRun(body[k]);
        }
        if (typeof body.receipt === "string") body.receipt = mapSlot("RECEIPT", body.receipt);
        if (body.checked_revision !== undefined) body.checked_revision = "<CHECKED>";
        for (const k of ["expires_at", "retry_at", "from", "until"]) {
          if (body[k] !== undefined && body[k] !== null) {
            body[k] = "<TS>";
          }
        }
        if (Array.isArray(body.results)) {
          body.results = body.results.map((r: Record<string, unknown>) =>
            "duration_ms" in r ? { ...r, duration_ms: 0 } : r,
          );
        }
        if (body.kind === "note_answered" && body.note && typeof body.note === "object") {
          const noteObj = { ...(body.note as Record<string, unknown>) };
          if (typeof noteObj.decision === "string") {
            noteObj.decision = mapSlot("DEC", noteObj.decision);
          }
          body.note = noteObj;
        }
        if (body.kind === "node_failed" && body.failure && typeof body.failure === "object") {
          const failObj = { ...(body.failure as Record<string, unknown>) };
          if (typeof failObj.step === "string") failObj.step = mapSlot("STEP", failObj.step);
          if (typeof failObj.decision === "string") {
            failObj.decision = mapSlot("DEC", failObj.decision);
          }
          if (Array.isArray(failObj.unanswered)) {
            failObj.unanswered = failObj.unanswered.map((item: Record<string, unknown>) =>
              typeof item.decision === "string"
                ? { ...item, decision: mapSlot("DEC", item.decision) }
                : item,
            );
          }
          body.failure = failObj;
        }
        return {
          run: runPh,
          seq: ev.seq,
          at: "<TS>",
          actor: {
            kind: ev.actor.kind,
            id: ev.actor.id,
            via: "<SURFACE>",
            relayed_by: ev.actor.relayed_by ?? null,
          },
          body,
        };
      });
      return JSON.stringify(normalized, null, 2);
    };

    expect(canonicalize(webEvents)).toBe(canonicalize(cliEvents));
    const webNoted = webEvents.find((e) => e.body.kind === "decision_noted");
    const webResolved = webEvents.find((e) => e.body.kind === "decision_resolved");
    // Each signed over the run as it had read it: the window with the note it had kept before, the
    // CLI, which sends both at once, without it.
    expect(webResolved?.body.checked_revision).toBe(webNoted?.seq);
    expect(cliResolved?.body.checked_revision).toBe((cliNoted?.seq ?? 0) - 1);
    expect(webNoted?.actor.via).toBe("web");
    expect(cliNoted?.actor.via).toBe("cli");
    expect(webNoted?.actor.id).toBe(cliNoted?.actor.id);
    expect(webNoted?.actor.relayed_by ?? null).toBeNull();
    expect(cliNoted?.actor.relayed_by ?? null).toBeNull();
    expect(webResolved?.actor.via).toBe("web");
    expect(cliResolved?.actor.via).toBe("cli");
    expect(webResolved?.actor.id).toBe(cliResolved?.actor.id);
    expect(webResolved?.actor.relayed_by ?? null).toBeNull();
    expect(cliResolved?.actor.relayed_by ?? null).toBeNull();

    expect(consoleErrors).toEqual([]);
    expect(pageErrors).toEqual([]);
  });

  test("signs a cap decision's grant in the engine's words and says what the engine granted", async ({
    page,
  }, testInfo) => {
    test.skip(
      !BEARER_TOKEN || !CAP_WORKFLOW || testInfo.project.name !== "chromium-desktop",
      "Desktop cap decision against the live daemon",
    );

    const consoleErrors: string[] = [];
    const pageErrors: string[] = [];
    page.on("console", (msg) => {
      if (msg.type() === "error") consoleErrors.push(msg.text());
    });
    page.on("pageerror", (err) => pageErrors.push(err.message));

    type Summary = { id: string; kind: string; open: boolean };
    const nextOpen = async (runId: string, answered: string[]): Promise<Summary> => {
      let found: Summary | undefined;
      await expect
        .poll(
          async () => {
            const run = await rpcCall<{ decisions: Summary[] }>("run.get", { run_id: runId });
            found = run.decisions.find((d) => d.open && !answered.includes(d.id));
            return found?.kind ?? "";
          },
          { timeout: 20_000 },
        )
        .not.toBe("");
      return found as Summary;
    };

    // The workflow's one node always fails. Each retry a person signs is a node visit, and the
    // retry after the run's last visit stops at the visits cap.
    const started = await rpcCall<{ id: string }>("run.start", {
      workflow: CAP_WORKFLOW,
      request: "E2E cap decision",
    });
    const answered: string[] = [];
    let open = await nextOpen(started.id, answered);
    while (open.kind === "failure") {
      expect(answered.length).toBeLessThan(3);
      await rpcCall("decision.resolve", {
        run_id: started.id,
        decision_id: open.id,
        option: "retry",
      });
      answered.push(open.id);
      open = await nextOpen(started.id, answered);
    }
    expect(open.kind).toBe("cap");
    const decisionId = open.id;

    const view = await rpcCall<{
      menu: Array<{ option: string; label?: string | null; grant?: { amount: string } | null }>;
    }>("decision.get", { run_id: started.id, decision_id: decisionId });
    const grant = view.menu.find((entry) => entry.option === "grant");
    const label = grant?.label ?? "";
    const amount = grant?.grant?.amount ?? "";
    expect(label).not.toBe("");
    expect(amount).not.toBe("");

    const tok = await mintFreshWebToken();
    await page.goto(
      `${BASE_URL}/runs/${started.id}/decisions/${decisionId}?t=${encodeURIComponent(tok)}`,
      { waitUntil: "networkidle" },
    );
    const { box, signs } = runWindow(page);
    await expect(
      box.getByRole("heading", { name: "sort reached a limit. How should the run go on?" }),
    ).toBeVisible();
    await expect(box.getByText("3 node visits, at its cap of 3.")).toBeVisible();
    await expect(box.getByRole("textbox").first()).toHaveValue(amount);
    await signs(label);
    await expect(box.getByText(/^granted node sort /)).toBeVisible({ timeout: 10_000 });

    // The granted visit runs the node again, which fails again: the run then stops.
    answered.push(decisionId);
    const after = await nextOpen(started.id, answered);
    expect(after.kind).toBe("failure");
    await rpcCall("decision.resolve", {
      run_id: started.id,
      decision_id: after.id,
      option: "stop",
    });

    expect(consoleErrors).toEqual([]);
    expect(pageErrors).toEqual([]);
  });
});

test("recover a failed run without losing what is written for another", async ({ page }, info) => {
  test.setTimeout(75000);
  test.skip(
    !BEARER_TOKEN || !YUNTA_E2E_REPO || !SEEDED_LINES,
    "Requires the live workspace fixture",
  );
  const workflow = `recover-${info.project.name}`;
  const proof = `${workflow}.txt`;
  commitToRepo(
    `.yunta/workflows/${workflow}.yaml`,
    `version: 1
defaults:
  on_failure: { "*": { retry: 1 } }
nodes:
  check:
    kind: command
    script: |
      test -s ${proof} || { echo 'Missing receipt' >&2; exit 7; }
`,
  );
  const token = await mintFreshWebToken();
  const review = `${BASE_URL}/runs/${SEEDED_RUN_ID}/decisions/${SEEDED_DECISION_ID}`;
  await page.goto(`${review}?t=${encodeURIComponent(token)}`, { waitUntil: "networkidle" });
  const { thread, text, confirmation, asks, signs, picks } = runWindow(page);
  const written = "Keep the review in progress";
  await text.fill(written);
  await text.evaluate((el) => (el as HTMLTextAreaElement).setSelectionRange(5, 15, "backward"));

  // A run that fails meanwhile rings the bell and takes nothing from who writes.
  const failed = await rpcCall<{ id: string; failures: { exit_code: number }[] }>("run.start", {
    workflow,
    ask_always: true,
  });
  expect(failed.failures.map((f) => f.exit_code)).toEqual([7, 7]);
  const bell = page.getByRole("link", { name: /Review failures/ });
  await expect(bell).toBeVisible({ timeout: 10000 });
  await expect(text).toBeFocused();
  await expect(text).toHaveValue(written);
  expect(
    await text.evaluate((element) => {
      const el = element as HTMLTextAreaElement;
      return [el.selectionStart, el.selectionEnd, el.selectionDirection];
    }),
  ).toEqual([5, 15, "backward"]);

  // It leads to the window of that run, which says what broke and how to go on.
  await bell.click();
  await page.waitForURL(new RegExp(`/runs/${failed.id}`));
  await expect(thread.getByText("exit 7 · attempt 1")).toBeVisible();
  await expect(thread.getByText("Missing receipt").first()).toBeVisible();
  await maybeShot(page, info.project.name, "failure-review");
  await picks("Stop run…");
  const stop = confirmation.getByRole("button", { name: "Stop run" });
  await expect(stop).toBeEnabled();
  await stop.click();
  const get = (run_id: string) =>
    rpcCall<{ status: string; follows?: { run: string } }>("run.get", { run_id });
  await expect.poll(async () => (await get(failed.id)).status).toBe("stopped");

  // The correction starts from the same box, with the words of the person.
  commitToRepo(proof, "Receipt\n");
  await text.fill("Read the receipt that is there");
  await signs("Start over");
  await page.waitForURL(
    (url) => /\/runs\/\w+$/.test(url.pathname) && !url.href.includes(failed.id),
  );
  const corrected = new URL(page.url()).pathname.split("/").pop() ?? "";
  await expect
    .poll(async () => (await get(corrected)).status, { timeout: 15_000 })
    .toBe("finished");
  expect((await get(corrected)).follows?.run).toBe(failed.id);
  expect((await get(failed.id)).status).toBe("stopped");
  await expect(page.getByRole("list", { name: "Steps" }).getByText("check")).toBeVisible();
  await maybeShot(page, info.project.name, "verified-correction");

  // Back at the review, on a phone too, what was written is there.
  if (info.project.name === "chromium-desktop")
    await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(review, { waitUntil: "networkidle" });
  await expect(text).toHaveValue(written);
  await expect(text).toBeInViewport();

  // Nothing is signed out of touch, nor over a run that moved meanwhile.
  const sign = await asks("Approve");
  await page.context().setOffline(true);
  try {
    // Nothing is left to sign with: the way on is to read the run again.
    await expect(sign).toHaveText("Read again");
    await expect(page.getByText(/^Disconnected/).first()).toBeVisible();
    await rpcCall("decision.note", {
      run_id: SEEDED_RUN_ID,
      decision_id: SEEDED_DECISION_ID,
      part: { kind: "changed_file", path: SEEDED_PLACE.slice(5) },
      text: "Recheck this diff before approval.",
    });
  } finally {
    await page.context().setOffline(false);
  }
  await expect(
    confirmation.getByText("The run moved while this was open. Read it again before you sign."),
  ).toBeVisible();
  await confirmation.getByRole("button", { name: "Read again" }).click();
  await expect(confirmation.getByText("Recheck this diff before approval.")).toBeVisible();
  await confirmation.getByRole("button", { name: "Back" }).click();
  await expect(text).toHaveValue(written);
});
