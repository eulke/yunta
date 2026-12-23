import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { expect, test } from "@playwright/test";

const BASE_URL = process.env.YUNTA_E2E_URL ?? "http://127.0.0.1:8787";
const BEARER_TOKEN = process.env.YUNTA_E2E_BEARER_TOKEN ?? "";

async function rpcCall<T>(
  method: string,
  params: Record<string, unknown>,
  token = BEARER_TOKEN,
): Promise<T> {
  if (!token) {
    throw new Error("YUNTA_E2E_BEARER_TOKEN is required for live workspace E2E");
  }
  const resp = await fetch(`${BASE_URL}/rpc`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${token}`,
    },
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
  });
  const body = (await resp.json()) as { result?: T; error?: unknown };
  if (body.result === undefined) {
    throw new Error(`${method} failed: ${JSON.stringify(body)}`);
  }
  return body.result;
}

function createIsolatedProjectRepo(prefix: string): { root: string; repoDir: string } {
  const base = fs.existsSync("/tmp") ? "/tmp" : os.tmpdir();
  const root = fs.mkdtempSync(path.join(base, prefix));
  const repoDir = path.join(root, "repo");
  fs.mkdirSync(path.join(repoDir, ".yunta/workflows"), { recursive: true });
  execFileSync("git", ["init", "-q", "-b", "main"], { cwd: repoDir, stdio: "pipe" });
  execFileSync("git", ["config", "user.email", "e2e@yunta.local"], { cwd: repoDir, stdio: "pipe" });
  execFileSync("git", ["config", "user.name", "Yunta E2E"], { cwd: repoDir, stdio: "pipe" });
  fs.writeFileSync(path.join(repoDir, ".yunta/config.yaml"), "project:\n  base: main\n");
  fs.writeFileSync(
    path.join(repoDir, ".yunta/workflows/e2e-stage.yaml"),
    [
      "version: 1",
      "description: Diagnose and fix checkout timeout defects",
      "defaults:",
      '  on_failure: { "*": ask }',
      "nodes:",
      "  review:",
      "    kind: gate",
      "    ask: always",
      "    message: Confirm stage delivery.",
      "    options:",
      "      - { id: approve, label: Approve }",
      "",
    ].join("\n"),
  );
  execFileSync("git", ["add", ".yunta/config.yaml", ".yunta/workflows/e2e-stage.yaml"], {
    cwd: repoDir,
    stdio: "pipe",
  });
  execFileSync("git", ["commit", "-q", "-m", "seed e2e stage repo"], {
    cwd: repoDir,
    stdio: "pipe",
  });
  return { root, repoDir };
}

function createIsolatedOperationRepo(prefix: string): { root: string; repoDir: string } {
  const base = fs.existsSync("/tmp") ? "/tmp" : os.tmpdir();
  const root = fs.mkdtempSync(path.join(base, prefix));
  const repoDir = path.join(root, "repo");
  fs.mkdirSync(path.join(repoDir, ".yunta/workflows"), { recursive: true });
  execFileSync("git", ["init", "-q", "-b", "main"], { cwd: repoDir, stdio: "pipe" });
  execFileSync("git", ["config", "user.email", "e2e@yunta.local"], { cwd: repoDir, stdio: "pipe" });
  execFileSync("git", ["config", "user.name", "Yunta E2E"], { cwd: repoDir, stdio: "pipe" });
  fs.writeFileSync(path.join(repoDir, ".yunta/config.yaml"), "project:\n  base: main\n");
  fs.writeFileSync(
    path.join(repoDir, ".yunta/workflows/e2e-op.yaml"),
    [
      "version: 1",
      "description: Published operation approval E2E workflow",
      "inputs:",
      "  request: { type: text, required: false }",
      "  order-id: { type: text, required: true }",
      "  note: { type: text, required: false }",
      "outputs:",
      "  ledger-ref: inputs.order-id",
      "defaults:",
      '  on_failure: { "*": ask }',
      "nodes:",
      "  approve:",
      "    kind: gate",
      "    ask: always",
      "    message: Confirm operation delivery.",
      "    options:",
      "      - { id: approve, label: Approve }",
      "",
    ].join("\n"),
  );
  execFileSync("git", ["add", ".yunta/config.yaml", ".yunta/workflows/e2e-op.yaml"], {
    cwd: repoDir,
    stdio: "pipe",
  });
  execFileSync("git", ["commit", "-q", "-m", "seed e2e operation repo"], {
    cwd: repoDir,
    stdio: "pipe",
  });
  return { root, repoDir };
}

test.describe("Live Workspace Stages E2E", () => {
  test("manages orgs, teams, workspace automations, read-only diagnosis, and work history on the real daemon", async ({
    page,
  }, testInfo) => {
    test.skip(!BEARER_TOKEN, "Requires live yunta daemon E2E environment");

    const slug = testInfo.project.name.toLowerCase().replace(/[^a-z0-9]+/g, "-");
    const projId = `stage-${slug}`;
    const orgId = `org-${slug}`;
    const orgName = `Acme ${slug}`;
    const teamId = `team-${slug}`;
    const teamName = `Core ${slug}`;
    const wsId = `ws-${slug}`;
    const wsName = `Payments ${slug}`;
    const requestText = `Fix checkout timeout defects for ${projId}`;

    const { root, repoDir } = createIsolatedProjectRepo("yunta-ws-stage-");
    const consoleErrors: string[] = [];
    const pageErrors: string[] = [];
    page.on("console", (msg) => {
      if (msg.type() === "error") consoleErrors.push(msg.text());
    });
    page.on("pageerror", (err) => pageErrors.push(err.message));

    try {
      await rpcCall("project.add", { name: projId, path: repoDir });
      const { token } = await rpcCall<{ token: string }>("token.create", {
        name: `ws-e2e-${slug}`,
        role: "admin",
        purpose: "gate_link",
      });

      await page.goto(`${BASE_URL}/settings/organization?t=${encodeURIComponent(token)}`, {
        waitUntil: "networkidle",
      });
      expect(new URL(page.url()).searchParams.has("t")).toBe(false);
      await expect(page.getByRole("heading", { name: "Organizations", exact: true })).toBeVisible();

      await page.getByRole("button", { name: "New organization" }).click();
      const orgDialog = page.getByRole("dialog", { name: "New organization" });
      await orgDialog.getByLabel("Organization name").fill(orgName);
      await orgDialog.getByLabel("Organization ID").fill(orgId);
      await orgDialog.getByLabel("Owners").fill("alice");
      await orgDialog.getByRole("button", { name: "Add owner" }).click();
      await orgDialog.getByLabel(projId, { exact: true }).check();
      await orgDialog.getByRole("button", { name: "Create organization" }).click();
      await expect(page.getByRole("heading", { name: orgName })).toBeVisible();

      await page.getByRole("button", { name: "New team" }).click();
      const teamDialog = page.getByRole("dialog", { name: "New team" });
      await teamDialog.getByLabel("Team name").fill(teamName);
      await teamDialog.getByLabel("Team ID").fill(teamId);
      await teamDialog.getByRole("combobox", { name: "Organization" }).selectOption(orgId);
      await teamDialog.getByLabel("Team members").fill("bob");
      await teamDialog.getByRole("button", { name: "Add member" }).click();
      await teamDialog.getByLabel(projId, { exact: true }).check();
      await teamDialog.getByRole("button", { name: "Create team" }).click();
      await expect(page.getByText(`team:${teamId}`)).toBeVisible();

      await page.reload({ waitUntil: "networkidle" });
      await expect(page.getByRole("heading", { name: orgName })).toBeVisible();
      await expect(page.getByText(`team:${teamId}`)).toBeVisible();

      await page.getByRole("button", { name: /^More( destinations)?$/ }).click();
      await page.getByRole("menuitem", { name: "Workspace overview" }).click();
      await expect(page).toHaveURL(/\/workspace/);
      await page.getByRole("button", { name: "New workspace" }).first().click();
      const wsDialog = page.getByRole("dialog", { name: "New workspace" });
      await wsDialog.getByLabel("Name", { exact: true }).fill(wsName);
      await wsDialog.getByLabel("Workspace ID").fill(wsId);
      await wsDialog.getByRole("combobox", { name: /Organization/ }).selectOption(orgId);
      await wsDialog.getByLabel(projId, { exact: true }).check();
      await wsDialog.getByRole("button", { name: "Create workspace" }).click();

      await expect(page.getByRole("heading", { name: wsName })).toBeVisible();
      await page.getByRole("tab", { name: "Projects" }).click();
      await expect(page.getByText(`${teamName} (team:${teamId})`)).toBeVisible();
      await expect(page.getByText("e2e-stage")).toBeVisible();

      await page.getByRole("tab", { name: "Automations" }).click();
      await page.getByRole("button", { name: "Add automation" }).click();
      const autoDialog = page.getByRole("dialog", { name: "New automation" });
      await autoDialog.getByLabel("Automation ID").fill("triage-bugs");
      await autoDialog.getByRole("combobox", { name: "Source" }).selectOption("github");
      await autoDialog.getByLabel("Pattern").fill("checkout");
      await autoDialog.getByRole("combobox", { name: "Project" }).selectOption(projId);
      await autoDialog.getByLabel("Workflow").fill("e2e-stage");
      await autoDialog.getByLabel("GitHub repository (optional)").fill("acme/payments");
      await autoDialog.getByLabel("Required labels (optional)").fill("bug, urgent");
      await autoDialog.getByRole("button", { name: "Create automation" }).click();

      await expect(page).toHaveURL(/\/workspace\?tab=automations/);
      await expect(page.getByText("triage-bugs")).toBeVisible();
      await expect(page.getByText("repo acme/payments")).toBeVisible();
      await expect(page.getByText("labels: bug, urgent")).toBeVisible();

      await page.reload({ waitUntil: "networkidle" });
      await expect(page).toHaveURL(/\/workspace\?tab=automations/);
      await expect(page.getByRole("heading", { name: wsName })).toBeVisible();
      await expect(page.getByRole("tab", { name: "Automations" })).toHaveAttribute(
        "aria-selected",
        "true",
      );
      await expect(page.getByText("triage-bugs")).toBeVisible();
      await expect(page.getByText("repo acme/payments")).toBeVisible();

      await page.goto(`${BASE_URL}/workspace?tab=members`, { waitUntil: "networkidle" });
      await expect(page).toHaveURL(/\/workspace\?tab=members/);
      await expect(page.getByRole("heading", { name: wsName })).toBeVisible();
      await expect(page.getByRole("tab", { name: "Members" })).toHaveAttribute(
        "aria-selected",
        "true",
      );

      const overflowWorkspace = await page.evaluate(
        () => document.documentElement.scrollWidth - window.innerWidth,
      );
      expect(overflowWorkspace).toBeLessThanOrEqual(1);

      await page.goto(`${BASE_URL}/work?tab=items`, { waitUntil: "networkidle" });
      await page.getByRole("button", { name: "Diagnose request" }).click();
      const diagDialog = page.getByRole("dialog", { name: "Diagnose request (read-only)" });
      await diagDialog.getByLabel("Request to diagnose").fill(requestText);
      await diagDialog.getByRole("button", { name: "Run read-only diagnosis" }).click();

      await expect(diagDialog.getByText("e2e-stage").first()).toBeVisible({ timeout: 10_000 });
      await diagDialog.getByRole("radio").first().check();
      const confirmBtn = diagDialog.getByRole("button", { name: "Confirm and submit work item" });
      await expect(confirmBtn).toBeDisabled();
      await diagDialog.getByRole("checkbox").check();
      await expect(confirmBtn).toBeEnabled();
      await confirmBtn.click();

      await expect(page.getByText(requestText)).toBeVisible({ timeout: 10_000 });
      const row = page.locator("li", { hasText: requestText }).first();
      await row.getByRole("button", { name: /History for/i }).click();
      const drawer = page.getByRole("dialog", { name: /Work item/i });
      await expect(drawer.getByText(requestText)).toBeVisible();
      await expect(drawer.getByText(/Routing decision:/i)).toBeVisible({ timeout: 10_000 });
      await expect(drawer.getByText("r1")).toBeVisible();

      expect(consoleErrors).toEqual([]);
      expect(pageErrors).toEqual([]);
    } finally {
      try {
        const wsList = await rpcCall<{ items: Array<{ id: string; revision?: number }> }>(
          "workspace.list",
          {},
        );
        const ws = wsList.items.find((item) => item.id === wsId);
        if (ws) {
          await rpcCall("workspace.remove", { id: ws.id, revision: ws.revision ?? 0 });
        }
      } catch {}
      try {
        const teamList = await rpcCall<{ items: Array<{ id: string; revision?: number }> }>(
          "team.list",
          {},
        );
        const team = teamList.items.find((item) => item.id === teamId);
        if (team) {
          await rpcCall("team.remove", { id: team.id, revision: team.revision ?? 0 });
        }
      } catch {}
      try {
        const orgList = await rpcCall<{ items: Array<{ id: string; revision?: number }> }>(
          "organization.list",
          {},
        );
        const org = orgList.items.find((item) => item.id === orgId);
        if (org) {
          await rpcCall("organization.remove", { id: org.id, revision: org.revision ?? 0 });
        }
      } catch {}
      try {
        await rpcCall("project.remove", { name: projId });
      } catch {}
      fs.rmSync(root, { recursive: true, force: true });
    }
  });

  test("shows exact submitted operation inputs before Accept and run and before signing owner approval on the real daemon", async ({
    page,
  }, testInfo) => {
    test.skip(!BEARER_TOKEN, "Requires live yunta daemon E2E environment");

    const slug = testInfo.project.name.toLowerCase().replace(/[^a-z0-9]+/g, "-");
    const ownerProjId = `op-owner-${slug}`;
    const consumerProjId = `op-consumer-${slug}`;
    const ownerWsId = `ws-op-owner-${slug}`;
    const consumerWsId = `ws-op-consumer-${slug}`;
    const opName = `refund-${slug}`;
    const requesterActor = `op-req-${slug}`;
    const approverActor = `op-approver-${slug}`;
    const requestText = `Refund duplicate charge for ${slug}`;
    const orderInput = 'ORD-99="vip"';
    const noteInput = "reason=duplicate & tag='a=b'";

    const ownerFixture = createIsolatedOperationRepo("yunta-op-owner-");
    const consumerFixture = createIsolatedProjectRepo("yunta-op-consumer-");
    const consoleErrors: string[] = [];
    const pageErrors: string[] = [];
    page.on("console", (msg) => {
      if (msg.type() === "error") consoleErrors.push(msg.text());
    });
    page.on("pageerror", (err) => pageErrors.push(err.message));

    let startedRunId: string | null = null;

    try {
      await rpcCall("project.add", { name: ownerProjId, path: ownerFixture.repoDir });
      await rpcCall("project.add", { name: consumerProjId, path: consumerFixture.repoDir });

      const { token: requesterToken } = await rpcCall<{ token: string }>("token.create", {
        name: requesterActor,
        role: "runner",
        purpose: "service",
      });
      const { token: approverToken } = await rpcCall<{ token: string }>("token.create", {
        name: approverActor,
        role: "approver",
        purpose: "gate_link",
      });

      await rpcCall("workspace.save", {
        workspace: {
          id: consumerWsId,
          name: `Consumer ${slug}`,
          projects: [consumerProjId],
          members: [{ subject: requesterActor, project: consumerProjId, access: "run" }],
        },
      });
      await rpcCall("workspace.save", {
        workspace: {
          id: ownerWsId,
          name: `Owner ${slug}`,
          projects: [ownerProjId],
          members: [{ subject: approverActor, project: ownerProjId, access: "approve" }],
          operations: [
            {
              name: opName,
              project: ownerProjId,
              workflow: "e2e-op",
              consumers: [consumerWsId],
              inputs: ["order-id", "note"],
              outputs: ["ledger-ref"],
            },
          ],
        },
      });

      const submitted = await rpcCall<{ id: string }>(
        "work.submit",
        {
          workspace: consumerWsId,
          operation: opName,
          workflow: "",
          request: requestText,
          inputs: { "order-id": orderInput, note: noteInput },
          idempotency_key: `e2e-op-inputs-${slug}-${Date.now()}`,
        },
        requesterToken,
      );

      await page.goto(`${BASE_URL}/work?tab=items&t=${encodeURIComponent(approverToken)}`, {
        waitUntil: "networkidle",
      });
      expect(new URL(page.url()).searchParams.has("t")).toBe(false);

      const row = page.locator("li", { hasText: requestText }).first();
      await expect(row).toBeVisible({ timeout: 10_000 });

      await row.getByRole("button", { name: `History for ${submitted.id}` }).click();
      const drawer = page.getByRole("dialog", { name: `Work item ${submitted.id}` });
      const drawerInputs = drawer.getByRole("region", { name: "Submitted operation inputs" });
      await expect(drawerInputs).toBeVisible({ timeout: 10_000 });
      await expect(drawerInputs.getByText(orderInput, { exact: true })).toBeVisible();
      await expect(drawerInputs.getByText(noteInput, { exact: true })).toBeVisible();
      await expect(drawerInputs.getByRole("textbox")).toHaveCount(0);
      await drawer.getByRole("button", { name: "Close drawer" }).click();

      await page.evaluate(
        (scope) => {
          window.localStorage.setItem("yunta.web.workspaceProject", JSON.stringify(scope));
        },
        { activeWorkspace: ownerWsId, activeProject: ownerProjId },
      );
      await page.goto(`${BASE_URL}/inbox`);
      const requests = page.getByRole("region", { name: "Team requests" });
      await expect(requests.getByText(requestText, { exact: true })).toBeVisible();
      await expect
        .poll(() => page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth))
        .toBeLessThanOrEqual(1);
      await requests.getByRole("button", { name: "Review request" }).click();
      const reviewDialog = page.getByRole("dialog", { name: "Review team request" });
      const reviewInputs = reviewDialog.getByRole("region", {
        name: "Submitted operation inputs",
      });
      await expect(reviewInputs).toBeVisible();
      await expect(reviewInputs.getByText(orderInput, { exact: true })).toBeVisible();
      await expect(reviewInputs.getByText(noteInput, { exact: true })).toBeVisible();
      await expect(reviewInputs.getByRole("textbox")).toHaveCount(0);

      const acceptBtn = reviewDialog.getByRole("button", { name: "Accept and run" });
      await expect(acceptBtn).toBeEnabled({ timeout: 10_000 });
      await acceptBtn.click();
      await expect(reviewDialog).toHaveCount(0, { timeout: 10_000 });

      await expect(requests.getByText(requestText, { exact: true })).toHaveCount(0);
      const runLink = page
        .getByRole("status")
        .filter({ hasText: "Request started" })
        .getByRole("link", { name: /^Run / });
      await expect(runLink).toBeVisible({ timeout: 10_000 });
      const runHref = await runLink.getAttribute("href");
      const runMatch = runHref?.match(/\/runs\/([^/?#]+)/);
      startedRunId = runMatch?.[1] ?? null;
      expect(startedRunId).toBeTruthy();

      await runLink.click();
      await expect(page).toHaveURL(/\/runs\//);
      const openDecisionLink = page.getByRole("link", {
        name: /Review changes|Review failure|Review decision|View decision/,
      });
      await expect(openDecisionLink).toBeVisible({ timeout: 10_000 });
      await openDecisionLink.click();
      await expect(page).toHaveURL(/\/decisions\//);

      const overviewInputs = page.getByRole("region", { name: "Submitted operation inputs" });
      await expect(overviewInputs).toBeVisible({ timeout: 10_000 });
      await expect(overviewInputs.getByText(orderInput, { exact: true })).toBeVisible();
      await expect(overviewInputs.getByText(noteInput, { exact: true })).toBeVisible();

      const overflowDecision = await page.evaluate(
        () => document.documentElement.scrollWidth - window.innerWidth,
      );
      expect(overflowDecision).toBeLessThanOrEqual(1);

      await page
        .getByRole("button", { name: /approve run/i })
        .first()
        .click();
      const confirmPanel = page.getByRole("region", {
        name: "Confirm decision: Approve run",
        exact: true,
      });
      const confirmInputs = confirmPanel.getByRole("region", {
        name: "Submitted operation inputs",
      });
      await expect(confirmInputs).toBeVisible();
      await expect(confirmInputs.getByText(orderInput, { exact: true })).toBeVisible();
      await expect(confirmInputs.getByText(noteInput, { exact: true })).toBeVisible();

      const ackBox = confirmPanel.getByRole("checkbox");
      if ((await ackBox.count()) > 0) {
        await ackBox.first().check();
      }
      const signBtn = confirmPanel.getByRole("button", { name: /sign approve run/i });
      await expect(signBtn).toBeEnabled({ timeout: 3_000 });
      await signBtn.click();
      await expect(page.getByText(/Resolved with/i)).toBeVisible({ timeout: 10_000 });

      expect(consoleErrors).toEqual([]);
      expect(pageErrors).toEqual([]);
    } finally {
      if (startedRunId) {
        try {
          await rpcCall("run.close", { run_id: startedRunId });
        } catch {}
      }
      for (const wsIdToRemove of [ownerWsId, consumerWsId]) {
        try {
          const wsList = await rpcCall<{ items: Array<{ id: string; revision?: number }> }>(
            "workspace.list",
            {},
          );
          const ws = wsList.items.find((item) => item.id === wsIdToRemove);
          if (ws) {
            await rpcCall("workspace.remove", { id: ws.id, revision: ws.revision ?? 0 });
          }
        } catch {}
      }
      for (const projToRemove of [ownerProjId, consumerProjId]) {
        try {
          await rpcCall("project.remove", { name: projToRemove });
        } catch {}
      }
      fs.rmSync(ownerFixture.root, { recursive: true, force: true });
      fs.rmSync(consumerFixture.root, { recursive: true, force: true });
    }
  });
});
