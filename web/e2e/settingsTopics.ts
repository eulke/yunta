import { expect, type Page } from "@playwright/test";

/** One set of destinations survives switching between the wide and compact layouts. */
export async function settingsTopic(page: Page, name: string) {
  const picker = page.getByLabel("Configuration category");
  await expect(picker).toBeAttached();
  if (await picker.isVisible()) await picker.selectOption({ label: name });
  else await page.getByRole("tab", { name, exact: true }).click();
  await expect(page.getByRole("tabpanel", { name, exact: true })).toBeVisible();
}
