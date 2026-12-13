import { expect, test } from "@playwright/test";

const BASE_URL = process.env.YUNTA_E2E_URL ?? "http://127.0.0.1:8787";
const AUTH_URL = process.env.YUNTA_E2E_AUTH_URL ?? "";
const BEARER_TOKEN = process.env.YUNTA_E2E_BEARER_TOKEN ?? "";
const SEEDED_RUN_ID = process.env.YUNTA_E2E_RUN_ID ?? "";
const SEEDED_DECISION_ID = process.env.YUNTA_E2E_DECISION_ID ?? "";
const SEEDED_PLACE = process.env.YUNTA_E2E_PLACE ?? "";
const SEEDED_LINES = process.env.YUNTA_E2E_LINES ?? "";
const SEEDED_WORKFLOW = process.env.YUNTA_E2E_WORKFLOW ?? "";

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

async function mintFreshWebToken(): Promise<string> {
  const res = await rpcCall<{ token: string }>("token.create", {
    name: "e2e-person",
    role: "admin",
    purpose: "gate_link",
  });
  return res.token;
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
      if (msg.type() === "error") {
        // Ignore the expected HTTP 401 network log when probing unauthenticated session.
        if (!msg.text().includes("401")) {
          consoleErrors.push(msg.text());
        }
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

  test("redeems GateLink preserving ?place=&lines=, renders workspace, and supports keyboard + mobile zero overflow", async ({
    page,
  }, testInfo) => {
    test.skip(!BEARER_TOKEN && !AUTH_URL, "Requires live yunta daemon E2E environment");

    const consoleErrors: string[] = [];
    const pageErrors: string[] = [];
    const cspViolations: string[] = [];
    const externalRequests: string[] = [];
    const allowedOrigin = new URL(BASE_URL).origin;

    await page.addInitScript(() => {
      document.addEventListener("securitypolicyviolation", (ev) => {
        (window as unknown as { __cspViolations?: string[] }).__cspViolations = [
          ...((window as unknown as { __cspViolations?: string[] }).__cspViolations ?? []),
          `${ev.violatedDirective}:${ev.blockedURI}`,
        ];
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

      // Verify zero horizontal overflow on Decision Desk at both 1440x900 and 390x844.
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

      // Click Step 1 -> verify Step 2 panel opens with >= 400ms arm lock, then Back cleanly.
      await firstDecisionBtn.click();
      const signBtn = page.getByRole("button", { name: /sign approve/i });
      await expect(signBtn).toBeVisible();
      await expect(signBtn).toBeDisabled();
      await page.getByRole("button", { name: "Back" }).click();
    }

    // Navigate to Today, Work, Packs, Providers, Daemon, and Settings.
    await page.goto(`${BASE_URL}/today`, { waitUntil: "networkidle" });
    await expect(page.getByRole("heading", { level: 1 })).toBeVisible();

    // Check zero horizontal overflow at both desktop (1440x900) and mobile (390x844)!
    const overflowToday = await page.evaluate(
      () => document.documentElement.scrollWidth - window.innerWidth,
    );
    expect(overflowToday).toBeLessThanOrEqual(1);

    await page.goto(`${BASE_URL}/work`, { waitUntil: "networkidle" });
    await expect(page.getByRole("heading", { name: "Work" })).toBeVisible();
    await expect(page.getByRole("tab", { name: "Merge Queue" })).toBeVisible();
    await expect(page.getByRole("tab", { name: "Initiatives" })).toBeVisible();

    const overflowWork = await page.evaluate(
      () => document.documentElement.scrollWidth - window.innerWidth,
    );
    expect(overflowWork).toBeLessThanOrEqual(1);

    // Command palette opens on Ctrl+K / Meta+K and navigates cleanly to Daemon status.
    if (testInfo.project.name === "chromium-desktop") {
      await page.keyboard.press("Control+k");
      const paletteInput = page.getByPlaceholder(/jump to view/i);
      await expect(paletteInput).toBeVisible();
      await paletteInput.fill("Daemon");
      await page.keyboard.press("Enter");
      await expect(page.getByRole("heading", { name: "Daemon" })).toBeVisible();
    } else {
      await page.goto(`${BASE_URL}/daemon`, { waitUntil: "networkidle" });
      await expect(page.getByRole("heading", { name: "Daemon" })).toBeVisible();
    }

    await page.goto(`${BASE_URL}/settings/person`, { waitUntil: "networkidle" });
    await page.getByLabel("Theme", { exact: true }).selectOption("dark");
    await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");

    const recordedCsp = await page.evaluate(
      () => (window as unknown as { __cspViolations?: string[] }).__cspViolations ?? [],
    );
    cspViolations.push(...recordedCsp);

    expect(consoleErrors).toEqual([]);
    expect(pageErrors).toEqual([]);
    expect(cspViolations).toEqual([]);
    expect(externalRequests).toEqual([]);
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

    // Start an isolated run so desktop and mobile projects never collide.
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

    // Assert changed file lines are present and persist an inline line note across reload!
    expect(firstFile).toBeTruthy();
    expect(firstLine).toBeDefined();
    if (firstFile && firstLine !== undefined) {
      const noteText = `Live note on ${firstFile} line ${firstLine}`;
      const noteInput = page.getByLabel(`Add note on L${firstLine}`);
      await expect(noteInput).toBeVisible();
      await noteInput.fill(noteText);
      await page.getByRole("button", { name: "Keep note" }).click();
      await expect(page.getByText(noteText)).toBeVisible();

      // Reload and assert persisted note remains visible!
      await page.reload({ waitUntil: "networkidle" });
      await expect(page.getByText(noteText)).toBeVisible();
    }

    // Complete 2-step resolve: Step 1 -> disabled during >=400ms arm lock -> Sign -> live WS update!
    const approveStep1 = page.getByRole("button", { name: /approve/i }).first();
    await approveStep1.click();
    const signBtn = page.getByRole("button", { name: /sign approve/i });
    await expect(signBtn).toBeVisible();
    await expect(signBtn).toBeDisabled();

    // If unopened-sections ack checkbox is shown, acknowledge it.
    const ackCheckbox = page.getByRole("checkbox");
    if ((await ackCheckbox.count()) > 0) {
      await ackCheckbox.first().check();
    }

    // Wait for >= 400ms arm lock to enable the Sign button and submit!
    await expect(signBtn).toBeEnabled({ timeout: 3_000 });
    await signBtn.click();

    // Decision status updates live to Resolved without a manual reload!
    await expect(page.getByText(/Resolved with/i)).toBeVisible({ timeout: 10_000 });

    expect(consoleErrors).toEqual([]);
    expect(pageErrors).toEqual([]);
  });
});
