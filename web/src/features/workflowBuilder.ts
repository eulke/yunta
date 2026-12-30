export const WORKFLOW_BUILDER = "yunta/workflow-builder";

export function workflowNameError(name: string, taken: boolean): string | null {
  if (!name) return null;
  if (!/^[a-z][a-z0-9-]{0,47}$/.test(name)) {
    return "Use up to 48 lowercase letters, digits or hyphens, starting with a letter.";
  }
  return taken ? "A workflow with this name already exists in this project." : null;
}
