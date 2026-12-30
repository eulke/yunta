import type { RunView } from "../protocol/generated";

export const WORKFLOW_BUILDER = "yunta/workflow-builder";
export const EXAMPLE_RUN = "example-run";

export function workflowExample({ id, workflow, route, decisions }: RunView) {
  return {
    id,
    workflow,
    steps: route.nodes
      .filter((node) => node.visits > 0)
      .map(({ path, visits }) => ({ path, visits })),
    choices: decisions.flatMap(({ node, resolved_option }) =>
      resolved_option ? [{ node, option: resolved_option }] : [],
    ),
  };
}

export type WorkflowExample = ReturnType<typeof workflowExample>;

export function workflowNameError(name: string, taken: boolean): string | null {
  if (!name) return null;
  if (!/^[a-z][a-z0-9-]{0,47}$/.test(name)) {
    return "Use up to 48 lowercase letters, digits or hyphens, starting with a letter.";
  }
  return taken ? "A workflow with this name already exists in this project." : null;
}
