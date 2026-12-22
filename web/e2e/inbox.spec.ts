import { spawnSync } from "node:child_process";
import { rmSync } from "node:fs";
import { join } from "node:path";
import { AxeBuilder } from "@axe-core/playwright";
import { expect, type Page, test } from "@playwright/test";
import { buildIsolatedEnv, makeShortTmpDir, YUNTA_BIN } from "./daemon";

async function accessible(page: Page) {
  const scan = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21aa"]).analyze();
  expect(
    scan.violations.map((v) => [v.id, v.nodes.map((n) => [n.target, n.failureSummary])]),
  ).toEqual([]);
}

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
    await expect(
      page.getByRole("main").getByText("README.md has content. Accept the project introduction?"),
    ).toBeVisible();
    await page
      .getByRole("button", { name: /repeat|check again/i })
      .first()
      .click();
    await page.getByRole("button", { name: /sign (repeat|check again)/i }).click();
    await page.getByRole("link", { name: /review gate for review/i }).click();
    expect(page.url()).not.toContain(first.decisions[0].id);
    await page
      .getByRole("button", { name: /accept/i })
      .first()
      .click();
    await page.getByRole("button", { name: /sign accept/i }).click();
    await page.getByRole("link", { name: /View run · finished/i }).click();
    await page.getByRole("tab", { name: "Receipt" }).click();
    await expect(page.getByText("Verified receipt", { exact: true })).toBeVisible();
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
