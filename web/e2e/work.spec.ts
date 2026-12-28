import { spawnSync } from "node:child_process";
import { rmSync } from "node:fs";
import { join } from "node:path";
import { test as base, expect, type Page } from "@playwright/test";
import type { RunGrantResult, RunView } from "../src/protocol/generated";
import { buildIsolatedEnv, makeShortTmpDir, YUNTA_BIN } from "./daemon";

type WorkRun = {
  initial: RunView;
  status: () => RunView;
  grant: (visits: number) => RunView;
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
        grant: (visits) =>
          cli<RunGrantResult>(["grant", initial.id, "--cap", "visits", String(visits)]).run,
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

test("Work confirms each action, raises a limit and preserves the run until deletion", async ({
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
  await test.step("Refuse an amount nobody can grant, and raise a limit the run has", async () => {
    await open(/^Raise a limit/);
    const amount = dialog.getByLabel("Amount to add");
    const limit = dialog.getByRole("combobox", { name: "Limit" });
    await expect(limit).toHaveValue("visits");
    for (const invalid of ["0", "-1", "2.5"]) {
      await amount.fill(invalid);
      await expect(dialog.getByRole("button", { name: "Raise the limit" })).toBeDisabled();
    }
    // The practice run has no limit in dollars, and a grant raises only a limit a run has.
    await limit.selectOption("cost");
    await expect(dialog.getByRole("alert")).toBeVisible();
    await expect(dialog.getByRole("button", { name: "Raise the limit" })).toBeDisabled();
    await limit.selectOption("visits");
    await amount.fill("37");
    const { revision } = status();
    await dialog.getByRole("button", { name: /37/ }).last().click();
    await expect(dialog).toBeHidden();
    expect(status().status).toBe("stopped");
    expect(status().revision).toBeGreaterThan(revision);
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
  const checkStale = async (action: RegExp, button: RegExp, input?: string) => {
    await open(action);
    if (input !== undefined) await dialog.getByRole("textbox").fill(input);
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
  await checkStale(/^Raise a limit/, /37/, "37");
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
