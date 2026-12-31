// Studio and the workflow engine share the same edit and diagnostic format.
// Reached by: `crates/domain-wasm/src/lib.rs`, `crates/domain/src/workflow.rs`, `crates/domain/src/edit.rs`, `web/src/lib/yamlList.ts`.

import { readFileSync } from "node:fs";
import { beforeAll, expect, it } from "vitest";
import type { Config } from "../protocol/generated";
import { initSync } from "../wasm/yunta_domain_wasm.js";
import { type DomainWasmEngine, loadDomainWasm } from "./domainWasm";
import { yamlList } from "./yamlList";

const source = `version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  review:
    kind: agent
    prompt: Review the patch
    outputs: {summary: text}
`;

let engine: DomainWasmEngine;
beforeAll(async () => {
  initSync({ module: readFileSync(new URL("../wasm/yunta_domain_wasm_bg.wasm", import.meta.url)) });
  engine = await loadDomainWasm();
});

it("keeps a workflow role and its default separate from its assigned agent profile", () => {
  const profile = { cli: "codex", model: "gpt-5.3-codex" } as const;
  const edit = engine.applyWorkflowEdit(source, [
    { op: "set_default_role", role: "reviewer" },
    { op: "set_role", role: "reviewer", agent_profile: profile },
    { op: "set_key", node: "review", key: "role", value: "reviewer" },
  ]);
  expect(edit.ok, edit.error).toBe(true);
  expect(edit.source).toContain("\n  role: reviewer\n");
  const config: Pick<Config, "agent_profiles" | "assignments"> = {
    agent_profiles: { auditor: { provider: "claude" } },
    assignments: { reviewer: { agent_profile: "auditor", source: "project" } },
  };
  const result = engine.parseAndCheckWorkflow(edit.source ?? "", config as Config);
  expect(result.diagnostics).toEqual([]);
  expect(result.graph?.roles?.reviewer).toEqual(profile);
  expect(result.graph?.nodes[0]?.role).toBe("reviewer");
  expect(result.graph?.role_bindings).toContainEqual({
    role: "reviewer",
    agent_profile: "auditor",
    source: "project",
  });
});

it("uses a same-name agent profile only when a role has no assignment or workflow model", () => {
  const config: Pick<Config, "agent_profiles"> = {
    agent_profiles: { reviewer: { provider: "claude" } },
  };
  const edit = engine.applyWorkflowEdit(source, [
    { op: "set_default_role", role: "reviewer" },
    { op: "set_role", role: "reviewer", agent_profile: { cli: "codex", model: "gpt-5.3-codex" } },
  ]);
  expect(edit.ok, edit.error).toBe(true);
  const before = engine.parseAndCheckWorkflow(edit.source ?? "", config as Config);
  expect(before.diagnostics).toEqual([]);
  expect(before.graph?.role_bindings).toContainEqual({
    role: "reviewer",
    agent_profile: "reviewer",
    source: "workflow",
  });
  const removed = engine.applyWorkflowEdit(edit.source ?? "", {
    op: "set_role",
    role: "reviewer",
    agent_profile: null,
  });
  expect(removed.ok, removed.error).toBe(true);
  const after = engine.parseAndCheckWorkflow(removed.source ?? "", config as Config);
  expect(after.diagnostics).toEqual([]);
  expect(after.graph?.role_bindings).toContainEqual({
    role: "reviewer",
    agent_profile: "reviewer",
    source: "agent_profile",
  });
});

it("keeps repeated reviewer roles in order even when a name looks like a YAML boolean", () => {
  const roles = ["reviewer", "false", "reviewer"];
  const edit = engine.applyWorkflowEdit(source, {
    op: "set_key",
    node: "review",
    key: "roles",
    value: yamlList(roles),
  });
  expect(edit.ok, edit.error).toBe(true);
  const config: Pick<Config, "agent_profiles"> = {
    agent_profiles: { reviewer: { provider: "claude" }, false: { provider: "codex" } },
  };
  const result = engine.parseAndCheckWorkflow(edit.source ?? "", config as Config);
  expect(result.diagnostics).toEqual([]);
  const property = result.graph?.nodes[0]?.properties?.find(([key]) => key === "roles");
  expect(JSON.parse(property?.[1] ?? "null")).toEqual(roles);
});

it.each([
  ["runner", 3, 3, source.replace("defaults:", "defaults:\n  runner: reviewer")],
  ["runner", 9, 5, `${source}    runner: reviewer\n`],
  ["runners", 9, 5, `${source}    runners: [reviewer, reviewer]\n`],
] as const)("points to the unsupported workflow key %s on line %i", (key, line, column, yaml) => {
  const result = engine.parseAndCheckWorkflow(yaml);
  expect(result.ok).toBe(false);
  expect(result.diagnostics[0]).toMatchObject({
    rule: "unknown-key",
    message: expect.stringContaining(`\`${key}\``),
    start_line: line,
    start_col: column,
  });
});
