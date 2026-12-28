import { AxeBuilder } from "@axe-core/playwright";
import { expect, type Page } from "@playwright/test";

/** The window of a run, for the walks that go through it. */
export function runWindow(page: Page) {
  const box = page.getByRole("region", { name: "Write to the run" });
  const thread = page.getByRole("region", { name: "Thread" });
  const text = page.locator("#run-message");
  const confirmation = page.locator("#run-confirmation");
  const evidence = page.locator(".run-side");
  const chat = page.getByRole("complementary", { name: "Side chat" });

  /** Closes the evidence, and the side chat where it covers the run. */
  const uncover = async () => {
    if (await evidence.isVisible()) await evidence.getByRole("button", { name: "Close" }).click();
    const back = chat.getByRole("button", { name: "Go to run" });
    if (await back.isVisible()) await back.click();
  };
  /**
   * Presses `button` in the box and gives the way to sign, once it can be pressed. It takes the
   * whole label: a part of one, or the step it leads to, may stand in the button beside it.
   */
  const asks = async (button: string) => {
    const label = button.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    await box.getByRole("button", { name: new RegExp(`^${label}(?= →|,|$)`) }).click();
    await expect(confirmation).toBeVisible();
    // What nobody opened, which has to be accepted, comes with what follows from the answer.
    await expect(confirmation).not.toContainText("Reading what follows");
    const accepts = confirmation.getByRole("checkbox");
    if (await accepts.count()) await accepts.check();
    // What does not fit on a small screen is read to its end before anybody can sign.
    const words = confirmation.locator(".run-to-sign");
    await words.evaluate((text) => text.scrollTo(0, text.scrollHeight));
    const sign = confirmation.locator(".run-bar [data-main]");
    await expect(sign).toBeEnabled();
    return sign;
  };
  return {
    box,
    thread,
    text,
    confirmation,
    evidence,
    chat,
    uncover,
    asks,
    /** Answers with `button`: presses it, reads what follows from it and signs. */
    async signs(button: string) {
      await (await asks(button)).click();
      await expect(confirmation).toBeHidden();
    },
    async picks(item: string | RegExp) {
      await page.getByRole("button", { name: "More actions" }).click();
      await page.getByRole("menuitem", { name: item }).click();
    },
    async reads(section: string) {
      await page.getByRole("button", { name: "Record", exact: true }).click();
      await evidence.getByRole("button", { name: section, exact: true }).click();
    },
  };
}

/** How far the page is wider than the screen, in pixels. */
export function overflowOf(page: Page): Promise<number> {
  return page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
}

/**
 * Holds what is on screen by the rules of WCAG 2.1 AA that a machine can check, once what comes in
 * has come: a colour halfway through its transition is not one that anybody reads.
 */
export async function accessible(page: Page) {
  await page.evaluate(async () => {
    const ends = (one: Animation) =>
      one.effect?.getComputedTiming().iterations !== Number.POSITIVE_INFINITY;
    await Promise.allSettled(
      document
        .getAnimations()
        .filter(ends)
        .map((one) => one.finished),
    );
  });
  const scan = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21aa"]).analyze();
  expect(
    scan.violations.map((v) => [v.id, v.nodes.map((n) => [n.target, n.failureSummary])]),
  ).toEqual([]);
}
