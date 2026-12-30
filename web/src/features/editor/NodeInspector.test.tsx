// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { useState } from "react";
import { afterEach, expect, it, vi } from "vitest";
import type { WasmGraphNode } from "../../lib/domainWasm";
import { type InspectorDraft, NodeInspector, type NodeInspectorProps } from "./NodeInspector";
import { useProjectRunners } from "./RunnerFields";

afterEach(cleanup);

const gate: WasmGraphNode = {
  id: "watch",
  kind: "gate",
  standby: false,
  invariant: false,
  start_line: 3,
  end_line: 10,
  after: [],
  reads: [],
  writes: [],
  on_failure: [],
  properties: [["external", "pull_request"]],
  options: [
    { id: "discuss", label: "Discuss", on: ["new_comment"] },
    { id: "closed", label: "Closed" },
  ],
};

function Inspector({
  node,
  apply,
}: {
  node: WasmGraphNode;
  apply: NodeInspectorProps["onApplyEdit"];
}) {
  const [draft, setDraft] = useState<InspectorDraft>({ rename: null, edit: null });
  return (
    <NodeInspector
      node={node}
      allNodeIds={[node.id]}
      edges={[]}
      rootProperties={[]}
      past={null}
      runners={useProjectRunners("shop", null)}
      ways={null}
      faults={[]}
      readOnly={false}
      draft={draft}
      onDraft={setDraft}
      onApplyEdit={apply}
      onSelect={() => {}}
      onBlocked={() => {}}
    />
  );
}
function inspect(node: WasmGraphNode) {
  const apply = vi.fn(() => true);
  render(<Inspector node={node} apply={apply} />);
  return apply;
}

it("edits a pull request route and its signals in one undo step", () => {
  const apply = inspect(gate);
  const choice = screen.getByRole("button", { name: "Edit option discuss" });
  expect(choice.textContent).toContain("a new comment arrives");
  fireEvent.click(choice);
  fireEvent.change(screen.getByLabelText("Option ID"), { target: { value: "consider" } });
  fireEvent.change(screen.getByLabelText("Add condition"), { target: { value: "ci_passed" } });
  expect(screen.queryByLabelText("Requires")).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Apply" }));
  expect(apply).toHaveBeenCalledWith(
    expect.objectContaining({
      op: "update_option",
      gate: "watch",
      from: "discuss",
      id: "consider",
    }),
    { op: "set_option_signals", gate: "watch", id: "consider", on: ["new_comment", "ci_passed"] },
  );
});

it("keeps the conditions control off ordinary decisions", () => {
  inspect({
    ...gate,
    properties: [],
    options: [{ id: "some", label: "Choose" }],
  });
  fireEvent.click(screen.getByRole("button", { name: "Edit option some" }));
  expect(screen.queryByLabelText("Add condition")).toBeNull();
  expect(screen.getByLabelText("Requires")).toBeTruthy();
});
