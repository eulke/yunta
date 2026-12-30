import { existsSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { expect, test } from "@playwright/test";

const manualRoot = resolve("../target/manual");
const home = pathToFileURL(resolve(manualRoot, "index.html")).href;

test("the manual works offline and every page fits the viewport", async ({ page }) => {
  const failures: string[] = [];
  page.on("pageerror", (error) => failures.push(error.message));
  page.on("requestfailed", (request) => failures.push(request.url()));
  page.on("request", (request) => {
    if (request.url().startsWith("http")) failures.push(request.url());
  });
  await page.goto(home);
  const links = await page
    .locator("#topics a")
    .evaluateAll((nodes) => nodes.map((node) => (node as HTMLAnchorElement).href));
  expect(links.length).toBeGreaterThan(25);
  for (const href of new Set([home, ...links])) {
    await page.goto(href);
    await expect(page.locator("main h1")).toHaveCount(1);
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth),
      href,
    ).toBe(true);
    expect(
      await page
        .locator("img")
        .evaluateAll((images) =>
          images.every((image) => (image as HTMLImageElement).naturalWidth > 0),
        ),
      href,
    ).toBe(true);
  }
  expect(failures).toEqual([]);
});

test("compare candidates, toggle Surco theme, and trace a YAML node with its mini-graph", async ({
  page,
}) => {
  await page.goto(home);
  await expect(page.locator("#outcome")).toContainText("Retry");
  await page.getByRole("button", { name: "Weakened test attempt" }).click();
  await expect(page.locator("#outcome")).toContainText("scope");
  await expect(page.locator("#outcome")).toContainText("Retry");
  await page.getByRole("button", { name: "Bounded 30s cap" }).click();
  await expect(page.locator("#outcome")).toContainText("Accept");
  await expect(page.locator("#outcome")).toContainText("30000");

  await page.locator("#theme-toggle").click();
  await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
  await expect(page.locator("main img[data-themed-svg]").first()).toHaveAttribute(
    "src",
    /\.dark\.svg$/,
  );
  await page.locator("#theme-toggle").click();
  await expect(page.locator("html")).toHaveAttribute("data-theme", "light");
  await expect(page.locator("main img[data-themed-svg]").first()).toHaveAttribute(
    "src",
    /\.light\.svg$/,
  );

  await page.goto(new URL("guides/writing-workflows.html", home).href);
  await page.locator(".yaml-graph-node", { hasText: "review" }).click();
  await expect(page.locator("pre mark")).toContainText("after: [fix]");
  await expect(page.locator("pre mark")).toContainText("max: 2");
  await expect(page.locator('.yaml-graph-node[aria-pressed="true"]')).toContainText("review");
});

test("switch Fragua paths, search with snippets, and publish agent-ready Markdown", async ({
  page,
}) => {
  await page.goto(new URL("gallery.html", home).href);
  await page.getByRole("button", { name: "Thorough" }).click();
  await expect(page.locator("#route")).toContainText("approve-plan");
  await page.getByRole("button", { name: "Quick" }).click();
  await expect(page.locator("#route")).not.toContainText("approve-plan");

  await page.goto(new URL("guides/bridges.html", home).href);
  await expect(page.getByRole("button", { name: "Copy page as Markdown" })).toBeVisible();
  await expect(page.locator("a.raw-md")).toHaveAttribute("href", /\.\.\/guides\/bridges\.md$/);
  await page.getByRole("searchbox").fill("recurring signals");
  await expect(page.locator("#results .result-snippet mark").first()).toBeVisible();
  await page.locator("#results a").first().click();
  await expect(page).toHaveURL(/learning\.html#/);
  await expect(page.locator("h1")).toContainText("repeat");

  expect(existsSync(resolve(manualRoot, "llms.txt"))).toBe(true);
  expect(existsSync(resolve(manualRoot, "llms-full.txt"))).toBe(true);
  const llms = readFileSync(resolve(manualRoot, "llms.txt"), "utf8");
  expect(llms).toContain("reference/cli-and-config.md");
  expect(llms).toContain("llms-full.txt");
});

test("the project site keeps links, assets, and search under its Pages prefix", async ({
  page,
}) => {
  const site = "https://eulke.github.io/yunta/";
  const failures: string[] = [];
  await page.route("**/*", async (route) => {
    const url = route.request().url();
    if (!url.startsWith(site)) {
      failures.push(url);
      return route.abort();
    }
    const file = new URL(url).pathname.slice(new URL(site).pathname.length) || "index.html";
    await route.fulfill({ path: resolve(manualRoot, file) });
  });
  await page.goto(site);
  await expect(page.getByRole("banner").getByRole("img", { name: "Yunta" })).toBeVisible();
  await page.getByRole("button", { name: "Bounded 30s cap" }).click();
  await expect(page.locator("#outcome")).toContainText("Accept");
  await page
    .locator("main")
    .getByRole("link", { name: "Connect GitHub, Jira, and Slack", exact: true })
    .click();
  await expect(page).toHaveURL(new URL("guides/bridges.html", site).href);
  await expect(
    page.getByRole("heading", { name: "Install a connector in Settings" }),
  ).toBeVisible();
  await expect(page.locator('meta[property="og:url"]')).toHaveAttribute("content", page.url());
  const images = await page.evaluate(() => [
    ...Array.from(
      document.querySelectorAll<HTMLLinkElement>('link[rel="icon"], link[rel="apple-touch-icon"]'),
      (icon) => icon.href,
    ),
    document.querySelector<HTMLMetaElement>('meta[property="og:image"]')?.content ?? "",
  ]);
  expect(images).toHaveLength(3);
  for (const url of images) {
    expect(url.startsWith(new URL("assets/", site).href)).toBe(true);
    await page.evaluate(async (href) => {
      const image = new Image();
      image.src = href;
      await image.decode();
    }, url);
  }
  await expect
    .poll(() =>
      page.locator("main img").evaluate((image) => (image as HTMLImageElement).naturalWidth),
    )
    .toBeGreaterThan(0);
  await page.getByRole("searchbox").fill("recurring signals");
  await page.locator("#results a").first().click();
  await expect(page).toHaveURL(new URL("guides/learning.html#find-recurring-signals", site).href);
  const revision = process.env.GITHUB_SHA ?? "main";
  const source = new URL(page.url()).pathname
    .slice(new URL(site).pathname.length)
    .replace(/\.html$/, ".md");
  await expect(page.locator("footer a").last()).toHaveAttribute(
    "href",
    `https://github.com/eulke/yunta/blob/${revision}/docs/${source}`,
  );
  expect(failures).toEqual([]);
});

test("practice, failed commands and receipts are reachable from a nested guide", async ({
  page,
}) => {
  const guide = new URL("guides/desktop.html", home);
  const tasks = [
    { label: "Practice locally", query: "first run", id: "practice-in-a-new-folder" },
    { label: "Recover a failed check", query: "retry", id: "recover-from-a-failed-command" },
    { label: "Verify a receipt", query: "receipt", id: "verify-the-receipt" },
  ];
  for (const { label, query, id } of tasks) {
    await page.goto(guide.href);
    const menu = page.getByRole("button", { name: "Toggle navigation" });
    if (await menu.isVisible()) await menu.click();
    const link = page.locator("#topics").getByRole("link", { name: label, exact: true });
    await link.click({ timeout: 3000 });
    await expect(page).toHaveURL(new URL(`tutorial.html#${id}`, home).href);
    const heading = page.locator(`#${id}`);
    await expect(heading).toBeInViewport();
    await expect(heading).toBeFocused();

    await page.goto(guide.href);
    const search = page.getByRole("searchbox");
    await search.fill(query);
    const top = page.locator("#results a").first();
    await expect(top).toHaveAttribute("href", `../tutorial.html#${id}`);
    expect(
      await top.evaluate((result) => {
        const bounds = result.getBoundingClientRect();
        return bounds.left >= 0 && bounds.right <= window.innerWidth;
      }),
    ).toBe(true);
    await search.press("ArrowDown");
    await expect(top).toBeFocused();
    await top.press("Enter");
    await expect(heading).toBeFocused();
    await expect(heading).toBeInViewport();
  }
});

test("recovery search supports punctuation, keyboard dismissal and the current page", async ({
  page,
}) => {
  await page.goto(new URL("guides/desktop.html", home).href);
  const search = page.getByRole("searchbox");
  await search.fill("X-Forwarded-Proto");
  const top = page.locator("#results a").first();
  await expect(top).toContainText("X-Forwarded-Proto");
  await search.press("Escape");
  await expect(search).toBeFocused();
  await expect(page.locator("#results")).toBeHidden();
  await search.fill("confirmation last line");
  await expect(top).toHaveAttribute("href", /desktop\.html#follow-and-answer-a-run/);
  await search.press("Enter");
  await expect(page.locator("#follow-and-answer-a-run")).toBeFocused();
  await expect(page.locator("#results")).toBeHidden();
});

test("home tasks take a reader directly to the matching instructions", async ({ page }) => {
  await page.goto(home);
  const actions = page.getByRole("navigation", { name: "Start here" }).getByRole("link");
  const destinations = await actions.evaluateAll((links) =>
    links.map((link) => (link as HTMLAnchorElement).href),
  );
  expect(destinations.length).toBeGreaterThan(4);
  for (const [index, destination] of destinations.entries()) {
    await actions.nth(index).press("Enter");
    await expect(page).toHaveURL(destination);
    await expect(page.locator(new URL(destination).hash)).toBeFocused();
    await page.goBack();
  }
  await page.getByRole("link", { name: "Try an example" }).click();
  await expect(page).toHaveURL(destinations[0]);
});
