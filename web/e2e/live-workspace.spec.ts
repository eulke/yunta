import { execFileSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { expect, type Page, test } from "@playwright/test";

const BASE_URL = process.env.YUNTA_E2E_URL ?? "http://127.0.0.1:8787";
const LOCAL_OPEN_URL = process.env.YUNTA_E2E_LOCAL_OPEN_URL ?? "";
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

async function providerRuns() {
  const page = await rpcCall<{ items: { id: string; workflow: string }[] }>("run.list", {
    all: true,
  });
  return page.items.filter((run) => run.workflow === "e2e-provider").map((run) => run.id);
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
      await expect(page.getByRole("button", { name: /copy link/i })).toBeVisible();
      // Guard against zero-height TonePill line-height regression (`leading-none` -> 0px).
      const pillLineHeight = await page
        .getByText("Needs you")
        .first()
        .evaluate((el) => Number.parseFloat(getComputedStyle(el).lineHeight));
      expect(pillLineHeight).toBeGreaterThanOrEqual(12);
      await expect(page.getByLabel("Review sections")).toBeVisible();
      const actions = page.getByRole("complementary", { name: "Decision", exact: true });
      await expect(actions).toBeInViewport();
      if ((page.viewportSize()?.width ?? 0) >= 1024) {
        const reading = await page.locator('[data-decision-reading="true"]').boundingBox();
        const panel = await actions.boundingBox();
        expect(panel?.x).toBeGreaterThanOrEqual((reading?.x ?? 0) + (reading?.width ?? 0) - 1);
        expect(panel?.height).toBeGreaterThan(300);
      }
      await maybeShot(page, testInfo.project.name, "decision-desk");

      // Reload preserves authorized ?place=&lines= cleanly!
      await page.reload({ waitUntil: "networkidle" });
      const reloadedUrl = new URL(page.url());
      if (SEEDED_PLACE) {
        expect(reloadedUrl.searchParams.get("place")).toBe(SEEDED_PLACE);
      }
      if (SEEDED_LINES) {
        expect(reloadedUrl.searchParams.get("lines")).toBe(SEEDED_LINES);
      }

      // Verify zero horizontal overflow on Decision Desk at 1440x900, 728x900, and 390x844.
      const overflowDecision = await page.evaluate(
        () => document.documentElement.scrollWidth - window.innerWidth,
      );
      expect(overflowDecision).toBeLessThanOrEqual(1);

      // Verify pinned Decision Bar primary option button stays visible above the fold.
      const firstDecisionBtn = page.getByRole("button", { name: /approve/i }).first();
      await expect(firstDecisionBtn).toBeVisible();
      const box = await firstDecisionBtn.boundingBox();
      const viewport = page.viewportSize();
      expect(box).not.toBeNull();
      if (box && viewport) {
        expect(box.y + box.height).toBeLessThanOrEqual(viewport.height + 2);
      }

      // Click Step 1 -> verify Step 2 locks reading column (`inert`), closes any composer, and enforces >= 400ms arm lock.
      await firstDecisionBtn.click();
      const signBtn = page.getByRole("button", { name: /sign approve/i });
      await expect(signBtn).toBeVisible();
      await expect(signBtn).toBeDisabled();
      await expect(page.locator('[data-decision-reading="true"]')).toHaveAttribute("inert", "");
      await expect(page.getByPlaceholder("Add a note…")).toHaveCount(0);
      await maybeShot(page, testInfo.project.name, "decision-confirm");
      await page.getByRole("button", { name: "Back" }).click();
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
    await expect(page.getByRole("button", { name: "New run" })).toHaveCount(0);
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
      !LOCAL_OPEN_URL || !STUDIO_WORKFLOW || testInfo.project.name !== "chromium-desktop",
      "Desktop Workflow Studio live mutation test over local yunta open loopback",
    );

    const consoleErrors: string[] = [];
    const pageErrors: string[] = [];
    page.on("console", (msg) => {
      if (msg.type() === "error") consoleErrors.push(msg.text());
    });
    page.on("pageerror", (err) => pageErrors.push(err.message));

    // Redeem the real single-use `yunta open` local loopback token first (sets HttpOnly cookie).
    await page.goto(LOCAL_OPEN_URL, { waitUntil: "networkidle" });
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

  test("preview providers, pause to configure runners and continue the same run without launching it", async ({
    page,
  }, testInfo) => {
    test.skip(!BEARER_TOKEN || !YUNTA_E2E_REPO, "Requires a seeded daemon");
    const initialRuns = await providerRuns();
    const token = await mintFreshWebToken();
    await page.goto(`${BASE_URL}/inbox?t=${encodeURIComponent(token)}`, {
      waitUntil: "networkidle",
    });
    await page.getByRole("button", { name: "New run", exact: true }).first().click();
    const setup = page.getByRole("dialog", { name: "Start a run" });
    await setup.getByLabel("Workflow", { exact: true }).selectOption("e2e-provider");
    const provider = setup.getByLabel("Runner for write");
    await expect(provider).toHaveValue("");
    const plan = setup.getByRole("region", { name: "Run providers" });
    await expect(provider).toHaveAccessibleDescription(
      "Workflow default · builder · claude · sonnet",
    );
    await provider.selectOption("alternate");
    await expect(setup.getByText("Checking workflow readiness…")).toHaveCount(0);
    await expect(provider).toHaveAccessibleDescription(
      "This run only · alternate · codex · Automatic",
    );
    await setup.getByLabel(/^Request/).fill("Keep my pending request");
    await plan.getByRole("button", { name: "Configure runners" }).click();
    await expect(page.getByRole("heading", { name: "Runners", exact: true })).toBeFocused();
    await expect(page.getByRole("button", { name: "Recheck and continue" })).toBeInViewport();
    await page.getByRole("button", { name: /builder.*claude/ }).click();
    await expect(page.getByLabel("Model", { exact: true })).toHaveValue("sonnet");
    await maybeShot(page, testInfo.project.name, "settings-runners");
    await page.getByLabel("Model", { exact: true }).fill("opus");
    await expect(page.getByRole("button", { name: "Recheck and continue" })).toBeDisabled();
    await expect(page.getByRole("button", { name: "Save", exact: true })).toBeEnabled();
    await page.getByRole("button", { name: "Discard", exact: true }).click();
    await page.getByRole("button", { name: "Discard changes", exact: true }).click();
    await page.getByLabel("Model", { exact: true }).waitFor({ state: "hidden" });
    await expect(page.getByRole("button", { name: /builder.*claude.*sonnet/ })).toBeVisible();
    await page.getByRole("button", { name: "Recheck and continue" }).click();
    await expect(setup.getByLabel(/^Request/)).toHaveValue("Keep my pending request");
    await expect(provider).toHaveValue("alternate");
    await expect(plan.getByText("Choose by step")).toHaveCount(0);
    await expect(setup.getByText("Checking workflow readiness…")).toHaveCount(0);
    await provider.scrollIntoViewIfNeeded();
    await maybeShot(page, testInfo.project.name, "provider-selection");
    const issues = setup.getByRole("alert", { name: "Preflight checks" });
    if (!TEST_PROVIDER) {
      await expect(issues).toBeVisible();
      await expect(setup.getByRole("button", { name: "Start run", exact: true })).toBeDisabled();
      await setup.getByRole("status").getByRole("button").click();
      await expect(issues).toBeFocused();
    }
    await provider.selectOption("");
    await expect(provider).toHaveValue("");
    await expect(setup.getByText("Checking workflow readiness…")).toHaveCount(0);
    await expect(provider).toHaveAccessibleDescription(
      "Workflow default · builder · claude · sonnet",
    );
    expect(await setup.evaluate((el) => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(1);
    expect(await providerRuns()).toEqual(initialRuns);
  });

  test("configure a runner, start with its model and preserve the workflow default", async ({
    page,
  }, testInfo) => {
    test.skip(!TEST_PROVIDER || !BEARER_TOKEN || !YUNTA_E2E_REPO, "Requires --with-test-provider");
    const initialRuns = await providerRuns();
    const read = (file: string) => readFileSync(join(YUNTA_E2E_REPO, ".yunta", file), "utf8");
    const workflow = read("workflows/e2e-provider.yaml");
    const token = await mintFreshWebToken();
    await page.goto(`${BASE_URL}/inbox?t=${encodeURIComponent(token)}`, {
      waitUntil: "networkidle",
    });
    await page.getByRole("button", { name: "New run", exact: true }).first().click();
    const setup = page.getByRole("dialog", { name: "Start a run" });
    await setup.getByLabel("Workflow", { exact: true }).selectOption("e2e-provider");
    const choice = setup.getByLabel("Runner for write");
    const start = setup.getByRole("button", { name: "Start run", exact: true });
    await expect(choice).toHaveAccessibleDescription(
      "Workflow default · builder · claude · sonnet",
    );
    await expect(setup.getByRole("alert", { name: "Preflight checks" })).toBeVisible();
    await expect(start).toBeDisabled();
    const request = "Summarize this project with the backup provider";
    await setup.getByLabel(/^Request/).fill(request);
    await setup.getByRole("button", { name: "Configure runners" }).click();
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
    await expect(page.getByRole("button", { name: "Recheck and continue" })).toBeInViewport();
    await page.getByRole("button", { name: "Recheck and continue" }).click();
    await expect(setup.getByLabel(/^Request/)).toHaveValue(request);
    await expect(choice).toHaveAccessibleDescription(/Workflow default · builder/);
    await choice.selectOption(runner);
    await expect(choice.locator("option:checked")).toHaveText(runner);
    await expect(choice).toHaveAccessibleDescription(
      `This run only · ${runner} · codex · gpt-5.3-codex`,
    );
    await expect(start).toBeEnabled();
    expect(await providerRuns()).toEqual(initialRuns);
    await maybeShot(page, testInfo.project.name, "alternate-ready");
    await start.click();
    await page.waitForURL(/\/runs\/[a-z0-9]+/i);
    const run_id = new URL(page.url()).pathname.split("/")[2];
    await expect
      .poll(async () => (await rpcCall<{ status: string }>("run.get", { run_id })).status, {
        timeout: 15_000,
      })
      .toBe("finished");
    expect((await providerRuns()).filter((id) => !initialRuns.includes(id))).toEqual([run_id]);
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

  test("persists inline decision note across reload and resolves decision via 2-step arm lock with live push", async ({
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

    const started = await rpcCall<{
      id: string;
      decisions: Array<{ id: string; open: boolean }>;
    }>("run.start", {
      workflow: SEEDED_WORKFLOW,
      request: "E2E live decision mutation",
      ask_always: true,
    });
    const openDec = started.decisions.find((d) => d.open);
    expect(openDec).toBeDefined();
    if (!openDec) return;

    const decisionView = await rpcCall<{
      diff_files?: Record<string, Array<[number, string]>>;
    }>("decision.get", { run_id: started.id, decision_id: openDec.id });
    const firstFile = Object.keys(decisionView.diff_files ?? {})[0];
    const firstLine = firstFile ? decisionView.diff_files?.[firstFile]?.[0]?.[0] : undefined;

    const tok = await mintFreshWebToken();
    const qs = new URLSearchParams({ t: tok });
    if (firstFile) {
      qs.set("place", `file:${firstFile}`);
      if (firstLine) {
        qs.set("lines", String(firstLine));
      }
    }

    await page.goto(`${BASE_URL}/runs/${started.id}/decisions/${openDec.id}?${qs.toString()}`, {
      waitUntil: "networkidle",
    });

    expect(firstFile).toBeTruthy();
    expect(firstLine).toBeDefined();
    if (firstFile && firstLine !== undefined) {
      const noteText = `Live note on ${firstFile} line ${firstLine}`;
      const noteInput = page.getByLabel(`Add note on L${firstLine}`);
      await expect(noteInput).toBeVisible();
      await noteInput.fill(noteText);
      await page.getByRole("button", { name: "Keep note" }).click();
      await expect(page.getByText(noteText)).toBeVisible();

      await page.reload({ waitUntil: "networkidle" });
      await expect(page.getByText(noteText)).toBeVisible();
    }

    const approveStep1 = page.getByRole("button", { name: /approve/i }).first();
    await approveStep1.click();
    const signBtn = page.getByRole("button", { name: /sign approve/i });
    await expect(signBtn).toBeVisible();
    await expect(signBtn).toBeDisabled();

    const ackCheckbox = page.getByRole("checkbox");
    if ((await ackCheckbox.count()) > 0) {
      await ackCheckbox.first().check();
    }

    await expect(signBtn).toBeEnabled({ timeout: 3_000 });
    await signBtn.click();

    await expect(page.getByText(/Resolved with/i)).toBeVisible({ timeout: 10_000 });

    expect(consoleErrors).toEqual([]);
    expect(pageErrors).toEqual([]);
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

    // 3. Leave inline note + resolve `approve` in the real Chromium React 19 UI.
    const noteInput = page.getByLabel(`Add note on L${firstLine}`);
    await expect(noteInput).toBeVisible();
    await noteInput.fill(noteText);
    await page.getByRole("button", { name: "Keep note" }).click();
    await expect(page.getByText(noteText)).toBeVisible();

    await page
      .getByRole("button", { name: /approve/i })
      .first()
      .click();
    const signBtn = page.getByRole("button", { name: /sign approve/i });
    await expect(signBtn).toBeVisible();
    const ackCheckbox = page.getByRole("checkbox");
    if ((await ackCheckbox.count()) > 0) {
      await ackCheckbox.first().check();
    }
    await expect(signBtn).toBeEnabled({ timeout: 3_000 });
    await signBtn.click();
    await expect(page.getByText(/Resolved with/i)).toBeVisible({ timeout: 10_000 });

    // The answer is visible before the scheduler opens the next gate.
    await expect(page.getByRole("link", { name: /Review gate for ship/i })).toBeVisible({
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
      question: string;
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
    await expect(page.getByText(view.question, { exact: true }).first()).toBeVisible();

    await page.getByRole("button", { name: label }).click();
    await expect(page.getByLabel(label, { exact: true })).toHaveValue(amount);
    const sign = page.getByRole("button", { name: `Sign ${label}` });
    await expect(sign).toBeEnabled({ timeout: 3_000 });
    await sign.click();

    await expect(page.getByText(/^granted node sort /).first()).toBeVisible({ timeout: 10_000 });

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

test("recover a failed run without losing the open review", async ({ page }, info) => {
  test.setTimeout(75000);
  test.skip(
    !BEARER_TOKEN || !YUNTA_E2E_REPO || !SEEDED_LINES,
    "Requires the live workspace fixture",
  );
  const workflow = `recover-${info.project.name}`;
  const check = `.yunta/workflows/${workflow}.yaml`;
  const proof = `${workflow}.txt`;
  const record = (name: string, contents: string) => {
    writeFileSync(join(YUNTA_E2E_REPO, name), contents);
    const git = (...args: string[]) => execFileSync("git", ["-C", YUNTA_E2E_REPO, ...args]);
    git("add", "--", name);
    git("commit", "-qm", `Add ${name}`, "--", name);
  };
  record(
    check,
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
  const query = new URLSearchParams({
    t: await mintFreshWebToken(),
    place: SEEDED_PLACE,
    lines: SEEDED_LINES,
  });
  await page.goto(`${BASE_URL}/runs/${SEEDED_RUN_ID}/decisions/${SEEDED_DECISION_ID}?${query}`, {
    waitUntil: "networkidle",
  });
  const before = page.url();
  const draft = page.getByLabel(`Add note on L${SEEDED_LINES}`);
  const text = "Keep the review in progress";
  await draft.fill(text);
  await draft.evaluate((el) => (el as HTMLTextAreaElement).setSelectionRange(5, 15, "backward"));
  const assertDraft = async () => {
    await expect(draft).toBeFocused();
    await expect(draft).toHaveValue(text);
    expect(
      await draft.evaluate((element) => {
        const el = element as HTMLTextAreaElement;
        return [el.selectionStart, el.selectionEnd, el.selectionDirection];
      }),
    ).toEqual([5, 15, "backward"]);
    expect(page.url()).toBe(before);
  };
  const failed = await rpcCall<{ id: string; failures: { exit_code: number }[] }>("run.start", {
    workflow,
    ask_always: true,
  });
  expect(failed.failures.map((f) => f.exit_code)).toEqual([7, 7]);
  const notice = page.getByRole("button", { name: /Review failures/ });
  await expect(notice).toBeVisible({ timeout: 10000 });
  await assertDraft();
  const dialog = page.getByRole("dialog");
  for (let i = 0; i < 60 && !(await notice.evaluate((el) => el === document.activeElement)); i++) {
    await page.keyboard.press("Shift+Tab");
  }
  await expect(notice).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(dialog).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(dialog).toBeHidden();
  await assertDraft();
  await notice.click();
  await expect(dialog.getByRole("listitem").filter({ hasText: "Exit 7" })).toHaveCount(2);
  await maybeShot(page, info.project.name, "failure-review");
  await dialog.getByRole("button", { name: "Stop run…" }).click();
  await dialog.getByRole("button", { name: "Stop run", exact: true }).click();
  await expect(dialog.getByRole("heading", { name: "Run stopped" })).toBeVisible();
  const get = (run_id: string) =>
    rpcCall<{ status: string; corrects?: string }>("run.get", { run_id });
  expect((await get(failed.id)).status).toBe("stopped");
  record(proof, "Receipt\n");
  await dialog.getByRole("button", { name: "Prepare correction" }).click();
  const setup = page.getByRole("dialog", { name: "Run a correction" });
  await setup.getByRole("button", { name: "Start run" }).click();
  await dialog.getByRole("button", { name: "Verify receipt" }).click();
  await expect(dialog.getByText("Receipt verified", { exact: true })).toBeVisible();
  const href = await dialog.getByRole("link", { name: "Open run details" }).getAttribute("href");
  const corrected = href?.split("/").pop() ?? "";
  expect(corrected).not.toBe(failed.id);
  expect((await get(corrected)).corrects).toBe(failed.id);
  expect((await get(failed.id)).status).toBe("stopped");
  await maybeShot(page, info.project.name, "verified-correction");
  if (info.project.name === "chromium-desktop")
    await page.setViewportSize({ width: 390, height: 844 });
  await dialog.getByRole("button", { name: "Back to my work" }).click();
  await assertDraft();
  await expect(draft).toBeInViewport();
  await page.goto(`${BASE_URL}/inbox`, { waitUntil: "networkidle" });
  await page.getByRole("link", { name: "Resume private note" }).click();
  await assertDraft();
  await page
    .getByRole("button", { name: /approve/i })
    .first()
    .click();
  const sign = page.getByRole("button", { name: /sign approve/i });
  await expect(sign).toBeVisible();
  await expect(page.getByText(/One private note stays in this tab/)).toBeVisible();
  const unopened = page.getByRole("checkbox");
  if (await unopened.count()) await unopened.first().check();
  await expect(sign).toBeEnabled();
  await page.context().setOffline(true);
  try {
    await expect(sign).toBeDisabled();
    await expect(page.getByText(/Signing is paused/)).toBeVisible();
    await rpcCall("decision.note", {
      run_id: SEEDED_RUN_ID,
      decision_id: SEEDED_DECISION_ID,
      part: { kind: "changed_file", path: SEEDED_PLACE.slice(5) },
      text: "Recheck this diff before approval.",
    });
  } finally {
    await page.context().setOffline(false);
  }
  await expect(page.getByText(/Cancel and inspect the updated state/i)).toBeVisible();
  await expect(sign).toBeDisabled();
  await page.getByRole("button", { name: "Back", exact: true }).click();
  await expect(draft).toHaveValue(text);
  await expect(page.getByText(/your private note is from revision/i)).toBeVisible();
});
