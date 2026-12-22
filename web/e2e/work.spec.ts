import { spawnSync } from "node:child_process";
import { rmSync } from "node:fs";
import { join } from "node:path";
import { test as base, expect, type Page } from "@playwright/test";
import type { RunView } from "../src/protocol/generated";
import { buildIsolatedEnv, makeShortTmpDir, YUNTA_BIN } from "./daemon";

type WorkRun = {
  initial: RunView;
  status: () => RunView;
  grant: (tokens: number) => RunView;
  checkDeleted: () => void;
};

const test = base.extend<{ workRun: WorkRun }>({
  workRun: async ({ page }, use) => {
    const homeDir = makeShortTmpDir("yw-");
    const env = {
      ...buildIsolatedEnv({ homeDir, sockPath: join(homeDir, "work.sock"), noBrowser: true }),
      YUNTA_DATA_DIR: join(homeDir, "data"),
    };
    const invoke = (...args: string[]) =>
      spawnSync(YUNTA_BIN, args, {
        cwd: homeDir,
        env,
        encoding: "utf8",
      });
    function cli<T>(args: string[], code = 0): T {
      const result = invoke("--json", ...args);
      expect(result.status, result.stderr).toBe(code);
      return JSON.parse(result.stdout);
    }
    try {
      const initial = cli<RunView>(["practice", "--yes", "--directory", "intro"], 3);
      const { web_url } = cli<{ web_url: string }>(["open"]);
      await page.goto(web_url, { waitUntil: "networkidle" });
      await page.goto(new URL("/work?status=all&workflow=intro", page.url()).href);
      await expect(page.getByRole("button", { name: /Actions for run/ })).toBeVisible();
      await use({
        initial,
        status: () => cli(["status", initial.id]),
        grant: (tokens) => cli(["grant", initial.id, String(tokens)]),
        checkDeleted() {
          const result = invoke("--json", "status", initial.id);
          expect(result.status).toBe(1);
          expect(JSON.parse(result.stderr)).toMatchObject({
            code: "not_found",
            data: { entity: "run", id: initial.id },
          });
        },
      });
    } finally {
      invoke("daemon", "stop");
      rmSync(homeDir, { recursive: true, force: true });
    }
  },
});

function workActions(page: Page) {
  const menu = page.getByRole("button", { name: /Actions for run/ });
  const dialog = page.getByRole("dialog");
  const open = async (name: RegExp) => {
    await menu.click();
    await page.getByRole("menuitem", { name }).click();
    await expect(dialog).toBeVisible();
  };
  const confirm = async (name: string) => {
    await dialog.getByRole("button", { name, exact: true }).click();
    await expect(dialog).toBeHidden();
  };
  return { menu, dialog, open, confirm };
}

test("Work confirms each action, checks grant units and preserves the run until deletion", async ({
  page,
  workRun,
}) => {
  const { initial, status } = workRun;
  const { menu, dialog, open, confirm } = workActions(page);
  await test.step("Cancel leaves the run untouched, then confirm a stop", async () => {
    await open(/^Stop$/);
    await confirm("Cancel");
    expect(status()).toMatchObject({ status: "waiting", revision: initial.revision });
    await open(/^Stop$/);
    await confirm("Stop run");
    expect(status().status).toBe("stopped");
  });
  await test.step("Reject invalid grants and clear the amount on unit changes", async () => {
    await open(/^Grant cap/);
    const amount = dialog.getByLabel("Amount to add");
    const cap = dialog.getByRole("combobox", { name: "Cap" });
    for (const invalid of ["0", "-1", "2.5", "9007199254740991"]) {
      await amount.fill(invalid);
      await expect(dialog.getByRole("button", { name: "Grant cap" })).toBeDisabled();
    }
    for (const [unit, value, label] of [
      ["visits", "37", "37 visits"],
      ["wall_time", "10m", "10m"],
      ["memory", "512MiB", "512MiB"],
      ["tokens", "37", "37 weighted tokens"],
    ] as const) {
      await cap.selectOption(unit);
      await expect(amount).toHaveValue("");
      await amount.fill(value);
      await expect(dialog.getByRole("button", { name: `Add ${label}` })).toBeEnabled();
    }
    const next = initial.usage.cap + 37;
    await expect(dialog.getByText(/→/)).toContainText(next.toLocaleString("en-US"));
    await confirm("Add 37 weighted tokens");
    expect(status()).toMatchObject({ status: "stopped", usage: { cap: next } });
  });
  await test.step("Resume, close while retaining history, then delete the closed test run", async () => {
    await open(/^Resume$/);
    await confirm("Resume run");
    expect(status().status).toBe("waiting");
    await open(/^Close/);
    await confirm("Close run");
    expect(status().status).toBe("closed");
    await open(/^Delete/);
    await confirm("Cancel");
    expect(status().status).toBe("closed");
    await open(/^Delete/);
    await confirm("Delete run");
    await expect(menu).toHaveCount(0);
    workRun.checkDeleted();
    expect(new URL(page.url()).searchParams.get("workflow")).toBe("intro");
  });
});

test("Work blocks confirmations when another client changes the run or the browser goes offline", async ({
  page,
  workRun,
}) => {
  const { dialog, open, confirm } = workActions(page);
  const checkStale = async (action: RegExp, button: RegExp) => {
    await open(action);
    const submit = dialog.getByRole("button", { name: button });
    await expect(submit).toBeEnabled();
    const newer = workRun.grant(1);
    await expect(dialog.getByText(/run changed|state changed/i)).toBeVisible();
    await expect(submit).toBeDisabled();
    await confirm("Cancel");
    expect(workRun.status().revision).toBe(newer.revision);
  };
  await checkStale(/^Stop$/, /Stop run/);
  await open(/^Stop$/);
  await confirm("Stop run");
  await checkStale(/^Resume$/, /Resume run/);
  await checkStale(/^Grant cap/, /^Add .+ weighted tokens/);
  await open(/^Switch runner/);
  await dialog.getByRole("textbox").fill("other");
  const switchRunner = dialog.getByRole("button", { name: "Resume with runner" });
  await expect(switchRunner).toBeEnabled();
  workRun.grant(1);
  await expect(dialog.getByText(/run changed/i)).toBeVisible();
  await expect(switchRunner).toBeDisabled();
  await confirm("Cancel");
  await checkStale(/^Close/, /^Close run/);
  await checkStale(/^Delete/, /Force delete stopped run/);
  await open(/^Resume$/);
  const resume = dialog.getByRole("button", { name: "Resume run" });
  await expect(resume).toBeEnabled();
  await page.context().setOffline(true);
  try {
    await expect(resume).toBeDisabled();
    await expect(dialog.getByText(/reconnect/i)).toBeVisible();
    workRun.grant(1);
  } finally {
    await page.context().setOffline(false);
  }
  await expect(dialog.getByText(/run changed|state changed/i)).toBeVisible();
  await expect(resume).toBeDisabled();
  expect(workRun.status().status).toBe("stopped");
  await confirm("Cancel");
  await open(/^Delete/);
  await confirm("Force delete stopped run");
  workRun.checkDeleted();
});
