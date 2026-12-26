import { spawnSync } from "node:child_process";
import { rmSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "@playwright/test";
import { buildIsolatedEnv, makeShortTmpDir, YUNTA_BIN } from "./daemon";
import { accessible, runWindow } from "./runWindow";

test("first practice runs in CLI, repeats in Inbox and verifies on both clients", async ({
  page,
}) => {
  test.setTimeout(60000);
  const homeDir = makeShortTmpDir("yp-");
  const env = {
    ...buildIsolatedEnv({ homeDir, sockPath: join(homeDir, "y.sock"), noBrowser: true }),
    YUNTA_DATA_DIR: join(homeDir, "data"),
  };
  const cli = (args: string[], status = 0) => {
    const result = spawnSync(YUNTA_BIN, ["--json", ...args], {
      cwd: homeDir,
      env,
      encoding: "utf8",
    });
    expect(result.status, result.stderr + result.stdout).toBe(status);
    return JSON.parse(result.stdout);
  };
  try {
    cli(["practice", "--directory", "intro", "--dry-run"]);
    const first = cli(["practice", "--directory", "intro", "--yes"], 3);
    const web = cli(["open"]);
    await page.goto(web.web_url, { waitUntil: "networkidle" });
    const inbox = page.getByRole("region", { name: "Needs you" });
    await expect(inbox).toBeVisible();
    await accessible(page);
    await inbox.getByRole("link", { name: "Review", exact: true }).click();
    const { box, thread, evidence, signs, reads } = runWindow(page);
    const asks = page.getByRole("heading", {
      name: "README.md has content. Accept the project introduction?",
    });
    await expect(asks).toBeVisible();
    await accessible(page);
    await signs("Check again");
    // The check runs again and the same question comes back to the same box.
    await expect(thread.getByText(/^Check again · /)).toBeVisible();
    await expect(asks).toBeVisible();
    await signs("Accept");
    await expect(box.getByRole("button", { name: "Start follow-up" })).toBeVisible();
    await reads("Receipt");
    await expect(evidence.getByText("Verified receipt", { exact: true })).toBeVisible();
    expect(cli(["verify", first.id]).ok).toBe(true);
    const history = cli(["status", first.id]);
    expect(history.decisions.map((d: { resolved_option: string }) => d.resolved_option)).toEqual([
      "repeat",
      "accept",
    ]);
  } finally {
    spawnSync(YUNTA_BIN, ["daemon", "stop"], { env, cwd: homeDir });
    rmSync(homeDir, { recursive: true, force: true });
  }
});
