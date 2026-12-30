import type {
  Config,
  ConfigScope,
  KnownCli,
  NamingContext,
  ResolvedWorkspaceNames,
  WorkspaceNamingConfig,
} from "../protocol/generated";

export interface WasmDiagnostic {
  rule: string;
  node?: string;
  start_line: number;
  start_col: number;
  message: string;
  fix: string;
}

export interface WasmGateOption {
  id: string;
  on?: string[];
  label: string;
  requires?: string;
  fits?: string;
  to?: string;
  max?: number;
}

export interface WasmFailureRoute {
  pattern: string;
  action: "retry" | "to" | "ask" | string;
  target?: string;
  max?: number;
}

export interface WasmGraphNode {
  id: string;
  kind: "agent" | "tasks" | "command" | "gate" | "pull_request" | "call" | string;
  standby: boolean;
  invariant: boolean;
  start_line: number;
  end_line: number;
  description?: string;
  role?: string;
  detail?: string;
  properties?: [string, string | null][];
  after: string[];
  reads: string[];
  writes: string[];
  options: WasmGateOption[];
  on_failure: WasmFailureRoute[];
}

export interface WasmGraphEdge {
  id: string;
  from: string;
  to: string;
  kind: "read" | "after" | "gate" | "failure" | string;
  style: "arrow" | "open" | "thick" | "dotted" | string;
  role: "forward" | "branch" | "loop_back" | "side_lane" | string;
  label: string;
}

/** A role's portable default, independent of a machine's configured profiles. */
export interface WasmRoleDefault {
  cli: KnownCli;
  model: string;
  effort?: string;
}

/** How the workflow engine resolves a name at the destination Studio checks. */
export interface WasmRoleBinding {
  role: string;
  agent_profile: string;
  source: ConfigScope | "workflow" | "agent_profile";
  problem?: string;
}

export interface WasmWorkflowGraph {
  properties?: [string, string | null][];
  roles?: Record<string, WasmRoleDefault>;
  role_bindings?: WasmRoleBinding[];
  role_clis?: { cli: KnownCli; efforts: string[] }[];
  description: string;
  nodes: WasmGraphNode[];
  edges: WasmGraphEdge[];
}

export interface WasmWorkflowCheckResult {
  ok: boolean;
  diagnostics: WasmDiagnostic[];
  graph?: WasmWorkflowGraph;
}

export interface WasmWorkflowEditResult {
  ok: boolean;
  source?: string;
  error?: string;
}

export type WasmNamingFixture = Partial<NamingContext> & {
  active_branches?: string[];
  active_worktrees?: string[];
};

export interface WasmNamingPreviewResult {
  ok: boolean;
  resolved?: ResolvedWorkspaceNames;
  error?: string;
}

export type FailureAction =
  | { action: "ask" }
  | { action: "retry"; max: number }
  | { action: "to"; target: string; max: number };

/** Structural edits accepted by `yunta_domain::edit::WorkflowEdit`. */
export type WorkflowEditOp =
  | { op: "add_node"; id: string; kind: string; detail: string }
  | { op: "remove_node"; id: string }
  | { op: "rename_node"; from: string; to: string }
  | { op: "set_key"; node: string | null; key: string; value: string }
  | { op: "remove_key"; node: string | null; key: string }
  | { op: "set_default_role"; role: string | null }
  | { op: "set_role"; role: string; agent_profile: WasmRoleDefault | null }
  | { op: "connect"; from: string; to: string }
  | { op: "disconnect"; from: string; to: string }
  | {
      op: "add_option";
      gate: string;
      id: string;
      label: string;
      to: string | null;
      max: number | null;
    }
  | {
      op: "update_option";
      gate: string;
      from: string;
      id: string;
      label: string;
      to: string | null;
      max: number | null;
      requires: string | null;
      fits: string | null;
    }
  | {
      op: "set_option_signals";
      gate: string;
      id: string;
      on: string[];
    }
  | {
      op: "edit_failure_route";
      node: string;
      from: string | null;
      pattern: string;
      route: FailureAction | null;
    }
  | { op: "remove_option"; gate: string; id: string }
  | { op: "move_option"; gate: string; id: string; index: number }
  | { op: "set_route"; node: string; option_or_failure: string; to: string }
  | { op: "remove_route"; node: string; option_or_failure: string };

export interface DomainWasmEngine {
  parseAndCheckWorkflow(yaml: string, config?: Config | null): WasmWorkflowCheckResult;
  applyWorkflowEdit(
    yaml: string,
    edit: WorkflowEditOp | readonly WorkflowEditOp[],
  ): WasmWorkflowEditResult;
  previewWorkspaceNaming(
    config: WorkspaceNamingConfig,
    fixture: WasmNamingFixture,
  ): WasmNamingPreviewResult;
}

/** The generated bindings of `crates/domain-wasm`. */
export type DomainWasmModule = typeof import("../wasm/yunta_domain_wasm.js");

let engineOverride: DomainWasmEngine | null = null;
let engine: DomainWasmEngine | null = null;
let modulePromise: Promise<DomainWasmModule> | null = null;

/** Test-only hook to inject a deterministic engine (or real Node WASM module) in Vitest. */
export function setDomainWasmEngineForTest(override: DomainWasmEngine | null): void {
  engineOverride = override;
  if (!override) {
    engine = null;
    modulePromise = null;
  }
}

/** The module, fetched and instantiated the first time something of the page needs it. */
export function loadDomainWasmModule(): Promise<DomainWasmModule> {
  modulePromise ??= (async () => {
    const [wasmMod, wasmUrlMod] = await Promise.all([
      import("../wasm/yunta_domain_wasm.js"),
      import("../wasm/yunta_domain_wasm_bg.wasm?url"),
    ]);
    await wasmMod.default({ module_or_path: wasmUrlMod.default });
    return wasmMod;
  })().catch((err: unknown) => {
    // Clear cached rejection so transient network or fetch errors can recover on retry.
    modulePromise = null;
    throw err;
  });
  return modulePromise;
}

export async function loadDomainWasm(): Promise<DomainWasmEngine> {
  if (engineOverride) {
    return engineOverride;
  }
  engine ??= engineOf(await loadDomainWasmModule());
  return engine;
}

function engineOf(wasmMod: DomainWasmModule): DomainWasmEngine {
  return {
    parseAndCheckWorkflow(yaml: string, config?: Config | null): WasmWorkflowCheckResult {
      const raw =
        typeof wasmMod.parse_and_check_workflow_with_config === "function"
          ? wasmMod.parse_and_check_workflow_with_config(yaml, config ? JSON.stringify(config) : "")
          : wasmMod.parse_and_check_workflow(yaml);
      return JSON.parse(raw) as WasmWorkflowCheckResult;
    },
    applyWorkflowEdit(
      yaml: string,
      edit: WorkflowEditOp | readonly WorkflowEditOp[],
    ): WasmWorkflowEditResult {
      return JSON.parse(
        wasmMod.apply_workflow_edit(yaml, JSON.stringify(edit)),
      ) as WasmWorkflowEditResult;
    },
    previewWorkspaceNaming(
      config: WorkspaceNamingConfig,
      fixture: WasmNamingFixture,
    ): WasmNamingPreviewResult {
      return JSON.parse(
        wasmMod.preview_workspace_naming(JSON.stringify(config), JSON.stringify(fixture)),
      ) as WasmNamingPreviewResult;
    },
  };
}

export function defaultDetailForNodeKind(kind: string): string {
  switch (kind) {
    case "agent":
    case "tasks":
      return "Implement the requested task.";
    case "gate":
      return "Review before continuing.";
    case "pull_request":
      return "Automated delivery pull request";
    case "call":
      return "fragua";
    default:
      return "test";
  }
}
