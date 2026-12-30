import { describe, expect, it } from "vitest";
import type { WasmWorkflowGraph } from "../../lib/domainWasm";
import {
  buildStudioFlowElements,
  dependencyCycle,
  focusConnections,
  STANDBY_GROUP_ID,
} from "./studioLayout";

describe("buildStudioFlowElements", () => {
  const sampleGraph: WasmWorkflowGraph = {
    description: "Sample workflow",
    nodes: [
      {
        id: "plan",
        kind: "agent",
        standby: false,
        invariant: false,
        start_line: 5,
        end_line: 10,
        after: [],
        reads: [],
        writes: ["tasks"],
        options: [],
        on_failure: [],
      },
      {
        id: "review",
        kind: "gate",
        standby: false,
        invariant: false,
        start_line: 11,
        end_line: 18,
        after: ["plan"],
        reads: ["nodes.plan.tasks"],
        writes: [],
        options: [
          { id: "approve", label: "Approve", to: "implement" },
          { id: "adjust", label: "Adjust", to: "plan", max: 3 },
        ],
        on_failure: [],
      },
      {
        id: "implement",
        kind: "tasks",
        standby: false,
        invariant: false,
        start_line: 19,
        end_line: 24,
        after: ["review"],
        reads: ["nodes.plan.tasks"],
        writes: ["tree"],
        options: [],
        on_failure: [{ pattern: "*", action: "to", target: "repair", max: 1 }],
      },
      {
        id: "repair",
        kind: "agent",
        standby: true,
        invariant: false,
        start_line: 25,
        end_line: 29,
        after: [],
        reads: [],
        writes: ["tree"],
        options: [],
        on_failure: [],
      },
    ],
    edges: [
      {
        id: "read:plan->review#0",
        from: "plan",
        to: "review",
        kind: "read",
        style: "arrow",
        role: "forward",
        label: "tasks",
      },
      {
        id: "after:plan->review#1",
        from: "plan",
        to: "review",
        kind: "after",
        style: "open",
        role: "forward",
        label: "after",
      },
      {
        id: "gate:review:approve->implement#2",
        from: "review",
        to: "implement",
        kind: "gate",
        style: "thick",
        role: "branch",
        label: "approve",
      },
      {
        id: "gate:review:adjust->plan#3",
        from: "review",
        to: "plan",
        kind: "gate",
        style: "thick",
        role: "loop_back",
        label: "adjust",
      },
      {
        id: "fail:implement:*->repair#4",
        from: "implement",
        to: "repair",
        kind: "failure",
        style: "dotted",
        role: "side_lane",
        label: "*",
      },
    ],
  };

  // Reached by: `crates/domain-wasm/src/lib.rs`, `web/src/features/editor/WorkflowCanvas.tsx`.
  it("shows the assigned profile's icon on a role but leaves a workflow model without one", () => {
    const { nodes } = buildStudioFlowElements({
      graph: {
        ...sampleGraph,
        role_bindings: [
          { role: "plan", source: "workflow", agent_profile: "plan" },
          { role: "repair", source: "person", agent_profile: "fixer" },
          { role: "implement", source: "agent_profile", agent_profile: "implement" },
        ],
        nodes: sampleGraph.nodes.map((node) => ({ ...node, role: node.id })),
      },
      profiles: {
        plan: { provider: "codex", icon: "fox" },
        fixer: { provider: "codex", icon: "owl" },
        implement: { provider: "claude", icon: "fox" },
      },
      diagnostics: [],
      selectedNodeId: null,
    });
    const data = (id: string) => nodes.find((node) => node.id === id)?.data;
    expect(data("plan")).toMatchObject({ isRole: true, profileIcon: null });
    expect(data("repair")).toMatchObject({ isRole: true, profileIcon: "owl" });
    expect(data("implement")).toMatchObject({ isRole: false, profileIcon: "fox" });
  });

  it("places standby nodes inside the secondary standby group and preserves all 4 edge styles", () => {
    const { nodes, edges } = buildStudioFlowElements({
      graph: sampleGraph,
      diagnostics: [
        {
          rule: "unreachable-node",
          node: "implement",
          start_line: 19,
          start_col: 3,
          message: "Sample fault",
          fix: "Connect node",
        },
      ],
      selectedNodeId: "review",
    });

    const group = nodes.find((n) => n.id === STANDBY_GROUP_ID);
    expect(group).toBeDefined();
    const repair = nodes.find((n) => n.id === "repair");
    expect(repair?.parentId).toBe(STANDBY_GROUP_ID);

    const impl = nodes.find((n) => n.id === "implement");
    expect(impl?.type).toBe("workflowNode");
    if (impl?.type === "workflowNode") {
      expect(impl.data.faults).toHaveLength(1);
    }

    const styles = new Set(edges.map((e) => e.data?.edge.style));
    expect(styles).toEqual(new Set(["arrow", "open", "thick", "dotted"]));
    expect(edges.find((e) => e.data?.edge.role === "loop_back")?.sourceHandle).toBe("opt:adjust");
  });

  it("limits focus to incident edges and keeps every position and original edge", () => {
    const original = buildStudioFlowElements({
      graph: sampleGraph,
      diagnostics: [],
      selectedNodeId: "plan",
    });
    const focused = focusConnections(original, "plan");
    expect(focused.edges.map((e) => e.data?.edge.kind)).toEqual(["read", "after", "gate"]);
    expect(focused.nodes.map((n) => n.position)).toEqual(original.nodes.map((n) => n.position));
    expect(focused.nodes.find((n) => n.id === "implement")?.style?.opacity).toBeLessThan(1);
    expect(focused.nodes.find((n) => n.id === "review")?.style?.opacity ?? 1).toBe(1);
    expect(focusConnections(original, null).edges).toHaveLength(5);
  });

  it("reports the path through reads and dependencies and ignores bounded routes", () => {
    const after = sampleGraph.edges.find((edge) => edge.kind === "after");
    if (!after) throw new Error("Missing dependency");
    const edges = [
      ...sampleGraph.edges.filter((e) => e.kind !== "after"),
      { ...after, from: "review", to: "implement" },
    ];
    expect(dependencyCycle(edges, "implement", "plan")).toEqual([
      "implement",
      "plan",
      "review",
      "implement",
    ]);
    expect(dependencyCycle(edges, "review", "plan")).toEqual(["review", "plan", "review"]);
    expect(dependencyCycle(edges, "plan", "review")).toBeNull();
    expect(dependencyCycle(edges, "repair", "implement")).toBeNull();
  });
});
