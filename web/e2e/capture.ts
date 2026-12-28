// The pictures of the product that the manual shows, taken by the walk that has the screen ready.

import path from "node:path";
import { type Page, test } from "@playwright/test";

const DIR = process.env.YUNTA_E2E_SCREENSHOT_DIR;

/** Keeps what `page` shows as `<browser>-<name>.png`, when somebody asked for the pictures. */
export async function capture(page: Page, name: string): Promise<void> {
  if (!DIR) return;
  const file = path.join(DIR, `${test.info().project.name}-${name}.png`);
  // What a pointer has over it looks as no reader of the manual finds it.
  await page.mouse.move(0, 0);
  await page.screenshot({ path: file, animations: "disabled" });
}
