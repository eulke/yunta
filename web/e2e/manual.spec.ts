import { resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { expect, test } from "@playwright/test";

const home = pathToFileURL(resolve("../target/manual/index.html")).href;

test("the manual works offline and every page fits the viewport", async ({ page }) => {
  const failures: string[] = [];
  page.on("pageerror", (error) => failures.push(error.message));
  page.on("requestfailed", (request) => failures.push(request.url()));
  page.on("request", (request) => {
    if (request.url().startsWith("http")) failures.push(request.url());
  });
  await page.goto(home);
  const links = await page
    .locator("nav a")
    .evaluateAll((nodes) => nodes.map((node) => (node as HTMLAnchorElement).href));
  expect(links.length).toBeGreaterThan(20);
  for (const href of new Set([home, ...links])) {
    await page.goto(href);
    await expect(page.locator("main h1")).toHaveCount(1);
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth),
      href,
    ).toBe(true);
    expect(
      await page
        .locator("main img")
        .evaluateAll((images) =>
          images.every((image) => (image as HTMLImageElement).naturalWidth > 0),
        ),
      href,
    ).toBe(true);
  }
  expect(failures).toEqual([]);
});

test("compare two runs and trace a YAML node", async ({ page }) => {
  await page.goto(home);
  await expect(page.locator("#outcome")).toContainText("Retry");
  await page.getByRole("button", { name: "Corrected patch" }).click();
  await expect(page.locator("#outcome")).toContainText("Accept");
  await expect(page.locator("#outcome")).toContainText("$0");
  await page.goto(new URL("guides/writing-workflows.html", home).href);
  await page.getByRole("button", { name: "review · gate" }).click();
  await expect(page.locator("pre mark")).toContainText("after: [fix]");
  await expect(page.locator("pre mark")).toContainText("max: 2");
});

test("switch Fragua paths and find a section from a nested page", async ({ page }) => {
  await page.goto(new URL("gallery.html", home).href);
  await page.getByRole("button", { name: "Thorough" }).click();
  await expect(page.locator("#route")).toContainText("approve-plan");
  await page.getByRole("button", { name: "Quick" }).click();
  await expect(page.locator("#route")).not.toContainText("approve-plan");
  await page.goto(new URL("guides/bridges.html", home).href);
  await page.getByRole("searchbox").fill("recurring signals");
  await page.locator("#results a").first().click();
  await expect(page).toHaveURL(/learning\.html#/);
  await expect(page.locator("h1")).toContainText("repeat");
});
