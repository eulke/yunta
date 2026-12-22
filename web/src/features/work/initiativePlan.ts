import type { ResolvedOperationContract } from "../../lib/workspaceAccess";
import type { StageWaitFor, UpstreamNoChangesPolicy } from "../../protocol/generated";

export interface StageInputDraft {
  rowKey: number;
  key: string;
  value: string;
}

export interface StageDraft {
  rowKey: number;
  id: string;
  kind: "workflow" | "operation";
  project_id: string;
  workflow: string;
  operation: string;
  wait_for: StageWaitFor;
  on_upstream_no_changes: UpstreamNoChangesPolicy;
  after: string[];
  inputs: StageInputDraft[];
}

export interface UpstreamPlaceholderToken {
  label: string;
  keySuggestion: string;
  token: string;
}

const KEBAB_ID_RE = /^[a-z][a-z0-9-]{0,47}$/;

/** Extracts unique `(stageId, field)` references from `${stages.<id>.<field>}` placeholders. */
export function extractStageRefs(text: string): Array<{ stageId: string; field: string }> {
  const out: Array<{ stageId: string; field: string }> = [];
  const seen = new Set<string>();
  const prefix = "${stages.";
  let rest = text;
  while (true) {
    const start = rest.indexOf(prefix);
    if (start === -1) break;
    rest = rest.slice(start + prefix.length);
    const end = rest.indexOf("}");
    if (end === -1) break;
    const inner = rest.slice(0, end);
    rest = rest.slice(end + 1);
    const dot = inner.indexOf(".");
    if (dot <= 0) continue;
    const stageId = inner.slice(0, dot);
    const field = inner.slice(dot + 1);
    const key = `${stageId}\0${field}`;
    if (!seen.has(key)) {
      seen.add(key);
      out.push({ stageId, field });
    }
  }
  return out;
}

/** Returns true when `stageId` depends directly or transitively on `ancestorId`. */
export function dependsTransitively(
  stages: readonly StageDraft[],
  stageId: string,
  ancestorId: string,
): boolean {
  const byId = new Map<string, StageDraft>();
  for (const stage of stages) {
    const id = stage.id.trim();
    if (id) byId.set(id, stage);
  }
  const start = byId.get(stageId);
  if (!start) return false;
  const stack = [...start.after];
  const visited = new Set<string>();
  while (stack.length > 0) {
    const cur = stack.pop();
    if (!cur) continue;
    if (cur === ancestorId) return true;
    if (visited.has(cur)) continue;
    visited.add(cur);
    const node = byId.get(cur);
    if (node) {
      for (const dep of node.after) {
        stack.push(dep);
      }
    }
  }
  return false;
}

/**
 * Validates stage inputs and placeholders against public-only operation stage contracts and
 * workflow stage output visibility rules.
 */
export function validateInitiativeStageInputs(
  stages: readonly StageDraft[],
  contractsByName: ReadonlyMap<string, ResolvedOperationContract>,
): string[] {
  const errors: string[] = [];
  const byId = new Map<string, StageDraft>();
  for (const stage of stages) {
    const trimmed = stage.id.trim();
    if (trimmed) byId.set(trimmed, stage);
  }

  for (const stage of stages) {
    const stageId = stage.id.trim() || "(unnamed)";
    const ownContract =
      stage.kind === "operation" ? contractsByName.get(stage.operation.trim()) : undefined;

    for (const row of stage.inputs) {
      const key = row.key.trim();
      if (!key) continue;

      if (
        stage.kind === "operation" &&
        ownContract?.hasContract &&
        key !== "request" &&
        !ownContract.inputs.includes(key)
      ) {
        errors.push(
          `Stage "${stageId}" passes undeclared input "${key}" to operation "${ownContract.name}".`,
        );
      }

      for (const { stageId: refStage, field: refField } of extractStageRefs(row.value)) {
        const upstream = byId.get(refStage);
        if (!upstream) {
          errors.push(`Stage "${stageId}" references unknown stage "${refStage}".`);
          continue;
        }
        if (upstream.kind === "operation") {
          if (!refField.startsWith("outputs.")) {
            errors.push(
              `Stage "${stageId}" cannot reference private field "${refField}" on operation stage "${refStage}". Use \${stages.${refStage}.outputs.<name>}.`,
            );
            continue;
          }
          const outKey = refField.slice("outputs.".length);
          if (!KEBAB_ID_RE.test(outKey)) {
            errors.push(
              `Stage "${stageId}" references invalid output name "${outKey}" on operation stage "${refStage}".`,
            );
            continue;
          }
          if (!dependsTransitively(stages, stageId, refStage)) {
            errors.push(
              `Stage "${stageId}" references operation stage "${refStage}" output "${outKey}" without depending on "${refStage}" in after.`,
            );
          }
          const upContract = contractsByName.get(upstream.operation.trim());
          if (upContract?.hasContract && !upContract.outputs.includes(outKey)) {
            errors.push(
              `Stage "${stageId}" references undeclared output "${outKey}" on operation stage "${refStage}".`,
            );
          }
        } else {
          if (refField !== "pr_url" && refField !== "head_sha" && refField !== "merge_sha") {
            errors.push(
              `Stage "${stageId}" references unsupported field "${refField}" on stage "${refStage}".`,
            );
            continue;
          }
          if (refField === "merge_sha" && upstream.wait_for !== "merged") {
            errors.push(
              `Stage "${stageId}" cannot reference merge_sha on "${refStage}" when wait_for is pr_opened.`,
            );
          }
          if (!dependsTransitively(stages, stageId, refStage)) {
            errors.push(
              `Stage "${stageId}" references stage "${refStage}" without depending on "${refStage}" in after.`,
            );
          }
        }
      }
    }
  }

  return errors;
}

/**
 * Computes valid public placeholder tokens from upstream stages that `stage` depends on.
 * Never fabricates undeclared outputs or exposes private git fields on operation stages.
 */
export function buildUpstreamPlaceholderTokens(
  stage: StageDraft,
  allStages: readonly StageDraft[],
  contractsByName: ReadonlyMap<string, ResolvedOperationContract>,
): UpstreamPlaceholderToken[] {
  const stageId = stage.id.trim();
  const tokens: UpstreamPlaceholderToken[] = [];
  for (const other of allStages) {
    if (other.rowKey === stage.rowKey) continue;
    const upId = other.id.trim();
    if (!upId) continue;
    if (!stage.after.includes(upId) && !dependsTransitively(allStages, stageId, upId)) {
      continue;
    }
    if (other.kind === "operation") {
      const upContract = contractsByName.get(other.operation.trim());
      if (!upContract || upContract.outputs.length === 0) continue;
      for (const outName of upContract.outputs) {
        if (!KEBAB_ID_RE.test(outName)) continue;
        tokens.push({
          label: `${upId}.outputs.${outName}`,
          keySuggestion: outName,
          token: `\${stages.${upId}.outputs.${outName}}`,
        });
      }
    } else {
      tokens.push(
        {
          label: `${upId}.pr_url`,
          keySuggestion: "pr-url",
          token: `\${stages.${upId}.pr_url}`,
        },
        {
          label: `${upId}.head_sha`,
          keySuggestion: "head-sha",
          token: `\${stages.${upId}.head_sha}`,
        },
      );
      if (other.wait_for === "merged") {
        tokens.push({
          label: `${upId}.merge_sha`,
          keySuggestion: "merge-sha",
          token: `\${stages.${upId}.merge_sha}`,
        });
      }
    }
  }
  return tokens;
}
