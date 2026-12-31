import { AxeBuilder } from "@axe-core/playwright";
import { expect, type Locator, type Page } from "@playwright/test";

/** The window of a run, for the walks that go through it. */
export function runWindow(page: Page) {
  const box = page.getByRole("region", { name: "Write to the run" });
  const thread = page.getByRole("region", { name: "Thread" });
  const text = page.locator("#run-message");
  const confirmation = page.locator("#run-confirmation");
  const evidence = page.locator(".run-side");
  const chat = page.getByRole("complementary", { name: "Side chat" });
  const picks = async (item: string | RegExp) => {
    await page.getByRole("button", { name: "More actions" }).click();
    await page.getByRole("menuitem", { name: item }).click();
  };

  /** Closes the evidence, and the side chat where it covers the run. */
  const uncover = async () => {
    if (await evidence.isVisible()) await evidence.getByRole("button", { name: "Close" }).click();
    const back = chat.getByRole("button", { name: "Go to run" });
    if (await back.isVisible()) await back.click();
  };
  const main = confirmation.locator(".run-bar [data-main]");
  const read = async () => {
    // What nobody opened, which has to be accepted, comes with what follows from the answer.
    await expect(confirmation).not.toContainText("Reading what follows");
    const accepts = confirmation.getByRole("checkbox");
    if (await accepts.count()) await accepts.check();
    // What does not fit on a small screen is read to its end before anybody can sign.
    const words = confirmation.locator(".run-to-sign");
    await words.evaluate((text) => text.scrollTo(0, text.scrollHeight));
    await expect(main).toBeEnabled();
  };
  /**
   * Presses `button` in the box and gives the way to sign, once it can be pressed. It takes the
   * whole label: a part of one, or the step it leads to, may stand in the button beside it.
   */
  const asks = async (button: string) => {
    const label = button.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    await box.getByRole("button", { name: new RegExp(`^${label}(?:\\s*,|$)`) }).click();
    await expect(confirmation).toBeVisible();
    await read();
    // A newer revision can replace the signature with a request to read again.
    const again = confirmation.getByRole("button", { name: "Read again", exact: true });
    if (await again.isVisible()) {
      await expect(confirmation).toContainText("The run moved while this was open.");
      const heading = confirmation.locator(".run-to-sign > h2");
      const choice = await heading.innerText();
      await again.click();
      await read();
      await expect(heading).toHaveText(choice);
    }
    return main.filter({ hasNotText: /^Read again$/ });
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
    picks,
    async reads(section: string) {
      await picks("Record");
      await evidence.getByRole("button", { name: section, exact: true }).click();
    },
  };
}

/** How far the page is wider than the screen, in pixels. */
export function overflowOf(page: Page): Promise<number> {
  return page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
}

/**
 * What nobody can tell from the page, or read whole, of the steps of a run and of `card`: a sign or
 * a line in the color behind it, a card with no edge, a text that leaves its box.
 */
export function lostOnScreen(card: Locator): Promise<string[]> {
  return card.evaluate((element) => {
    const behind = getComputedStyle(document.body).backgroundColor;
    const drawsLine = (style: CSSStyleDeclaration) =>
      Number.parseFloat(style.borderTopWidth) > 0 && style.borderTopColor !== behind;
    const isWhole = (one: Element) => {
      const text = document.createRange();
      text.selectNodeContents(one);
      const [inside, box] = [text.getBoundingClientRect(), one.getBoundingClientRect()];
      return inside.right <= box.right + 1 && inside.bottom <= box.bottom + 1;
    };
    const steps = [...document.querySelectorAll(".route-rail li")];
    const lost = [
      ...steps.flatMap((step) => [...step.querySelectorAll("svg")]),
      ...element.querySelectorAll("svg"),
    ].flatMap((sign) =>
      getComputedStyle(sign).stroke === behind ? [`sign ${sign.outerHTML}`] : [],
    );
    for (const step of steps.slice(0, -1))
      if (!drawsLine(getComputedStyle(step, "::after")))
        lost.push(`line after ${step.textContent}`);
    if (!drawsLine(getComputedStyle(element))) lost.push("edge of the card");
    for (const box of [element, ...document.querySelectorAll(".route-rail .visits-pill")])
      if (!isWhole(box)) lost.push(`text of ${box.textContent}`);
    return lost;
  });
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
