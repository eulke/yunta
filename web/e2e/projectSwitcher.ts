import { expect, type Page } from "@playwright/test";

export function projectRow(page: Page, project: string, workspace?: string) {
  const scope = workspace ? `access in ${workspace}` : "without a workspace";
  return page
    .getByRole("dialog", { name: "Switch project" })
    .getByRole("button", { name: /^Open / })
    .filter({ has: page.getByText(project, { exact: true }) })
    .filter({ has: page.getByText(scope, { exact: true }) });
}

export async function switchProject(page: Page, project: string, workspace?: string) {
  await page.getByRole("button", { name: /^Switch project, / }).click();
  const dialog = page.getByRole("dialog", { name: "Switch project" });
  if (workspace) await dialog.getByRole("tab", { name: "Workspaces" }).click();
  const target = workspace ? `${project} in ${workspace}` : project;
  await projectRow(page, project, workspace).click();
  await expect(
    page.getByRole("button", { name: `Switch project, ${target}`, exact: true }),
  ).toBeVisible();
}
