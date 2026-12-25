import { expect, type Page } from "@playwright/test";

/** Opens the New run screen from the header and picks `workflow` in it. */
export async function newRunOf(page: Page, workflow: string) {
  await page.getByRole("link", { name: "New run", exact: true }).click();
  await page.getByRole("button", { name: /^Workflow: / }).click();
  await page.getByRole("combobox", { name: "Find a workflow" }).fill(workflow);
  await page.getByRole("option", { name: new RegExp(`^${workflow}\\b`) }).click();
  await expect(page.getByRole("button", { name: `Workflow: ${workflow}` })).toBeVisible();
}
