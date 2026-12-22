import { describe, expect, it } from "vitest";
import {
  buildUpstreamPlaceholderTokens,
  type StageDraft,
  validateInitiativeStageInputs,
} from "../features/work/initiativePlan";
import {
  patchAutomationSource,
  toAutomationDraft,
  toAutomationRulePayload,
  validateAutomationDraft,
} from "../features/workspace/automationRules";
import type { OrganizationListResult, Workspace } from "../protocol/generated";
import {
  getAvailableOperationContracts,
  managedOrganizations,
  resolveOrganizationPermissions,
  resolveProjectAccess,
  resolveWorkspacePermissions,
} from "./workspaceAccess";

describe("workspaceAccess permission boundaries", () => {
  it("never derives run access from can_manage or another user's member grants", () => {
    const delegatedAdminWorkspace: Workspace = {
      id: "payments",
      name: "Payments",
      projects: ["api", "ledger"],
      can_manage: true,
      can_configure: false,
      members: [
        { subject: "bob", project: "api", access: "run" },
        { subject: "carol", project: "ledger", access: "approve" },
      ],
    };

    // Alice is a delegated workspace admin with no personal grant on `api` or `ledger`.
    expect(
      resolveProjectAccess(delegatedAdminWorkspace, "api", {
        actorId: "alice",
        role: "runner",
        catalogCanManage: false,
      }),
    ).toEqual({ access: null, canRun: false });

    // Even a server admin (`catalogCanManage: true`) does not derive run access from `can_manage`
    // or Bob's member grant when `project_access` is absent or empty.
    expect(
      resolveProjectAccess(delegatedAdminWorkspace, "api", {
        actorId: "alice",
        role: "admin",
        catalogCanManage: true,
      }),
    ).toEqual({ access: null, canRun: false });

    // Without caller identity on an unredacted manager payload, fails closed.
    expect(
      resolveProjectAccess(delegatedAdminWorkspace, "api", {
        catalogCanManage: true,
      }),
    ).toEqual({ access: null, canRun: false });
  });

  it("treats Workspace.project_access as authoritative even when empty", () => {
    const emptyProjection: Workspace = {
      id: "payments",
      name: "Payments",
      projects: ["api"],
      can_manage: true,
      can_configure: true,
      project_access: {},
      members: [{ subject: "alice", project: "api", access: "approve" }],
    };

    expect(
      resolveProjectAccess(emptyProjection, "api", {
        actorId: "alice",
        role: "admin",
        catalogCanManage: true,
        workflows: [
          { project: "api", workflow: "ship", description: "", access: "approve", can_run: true },
        ],
      }),
    ).toEqual({ access: null, canRun: false });

    const scopedProjection: Workspace = {
      ...emptyProjection,
      projects: ["api", "docs"],
      project_access: { api: "run", docs: "read" },
    };

    expect(
      resolveProjectAccess(scopedProjection, "api", { actorId: "alice", role: "runner" }),
    ).toEqual({ access: "run", canRun: true });
    expect(
      resolveProjectAccess(scopedProjection, "docs", { actorId: "alice", role: "runner" }),
    ).toEqual({ access: "read", canRun: false });
    // Viewer role still caps run access to read-only.
    expect(
      resolveProjectAccess(scopedProjection, "api", { actorId: "alice", role: "viewer" }),
    ).toEqual({ access: "read", canRun: false });
  });

  it("uses workspace.workflows access and can_run when project_access is absent", () => {
    const ws: Workspace = {
      id: "payments",
      name: "Payments",
      projects: ["api", "docs"],
      can_manage: true,
      members: [{ subject: "team:core", project: "api", access: "run" }],
    };

    const workflows = [
      {
        project: "api",
        workflow: "fix",
        description: "Fix",
        access: "run" as const,
        can_run: true,
      },
      {
        project: "docs",
        workflow: "build",
        description: "Build",
        access: "read" as const,
        can_run: false,
      },
    ];

    expect(
      resolveProjectAccess(ws, "api", { actorId: "carol", role: "runner", workflows }),
    ).toEqual({ access: "run", canRun: true });
    expect(
      resolveProjectAccess(ws, "docs", { actorId: "carol", role: "runner", workflows }),
    ).toEqual({ access: "read", canRun: false });
  });

  it("separates can_configure from can_manage and lets explicit false override global capability", () => {
    const orgOwnerForeignWs: Workspace = {
      id: "beta-ws",
      name: "Beta",
      projects: ["vault"],
      can_manage: false,
      can_configure: false,
    };
    expect(resolveWorkspacePermissions(orgOwnerForeignWs, true)).toEqual({
      canManage: false,
      canConfigure: false,
    });

    const delegatedAdminWs: Workspace = {
      id: "payments",
      name: "Payments",
      projects: ["api"],
      can_manage: true,
      can_configure: false,
    };
    expect(resolveWorkspacePermissions(delegatedAdminWs, true)).toEqual({
      canManage: true,
      canConfigure: false,
    });
    expect(resolveWorkspacePermissions(delegatedAdminWs, false)).toEqual({
      canManage: true,
      canConfigure: false,
    });

    const fullConfigWs: Workspace = {
      id: "owned",
      name: "Owned",
      projects: ["api"],
      can_manage: true,
      can_configure: true,
    };
    expect(resolveWorkspacePermissions(fullConfigWs, false)).toEqual({
      canManage: true,
      canConfigure: true,
    });
  });

  it("distinguishes server admin (can_create) from org owner (managed_ids)", () => {
    const ownerList: OrganizationListResult = {
      can_manage: true,
      can_create: false,
      managed_ids: ["acme"],
      items: [
        { id: "acme", name: "Acme", owners: ["alice"], projects: ["api"] },
        { id: "beta", name: "Beta", owners: [], projects: ["vault"] },
      ],
    };
    const perms = resolveOrganizationPermissions(ownerList);
    expect(perms.canCreate).toBe(false);
    expect(perms.canManageOrg("acme")).toBe(true);
    expect(perms.canManageOrg("beta")).toBe(false);
    expect(perms.canManageTeamInOrg("acme")).toBe(true);
    expect(perms.canManageTeamInOrg("beta")).toBe(false);
    expect(managedOrganizations(ownerList.items, perms).map((o) => o.id)).toEqual(["acme"]);

    const adminList: OrganizationListResult = {
      ...ownerList,
      can_create: true,
      managed_ids: ["acme", "beta"],
    };
    const adminPerms = resolveOrganizationPermissions(adminList);
    expect(adminPerms.canCreate).toBe(true);
    expect(adminPerms.canManageOrg("beta")).toBe(true);
  });

  it("reads consumer operation contracts from available_contracts on that workspace alone with available_operations fallback", () => {
    const withContracts: Workspace = {
      id: "shop",
      name: "Shop",
      projects: ["storefront"],
      operations: [
        {
          name: "own-op",
          project: "storefront",
          workflow: "ship",
          consumers: ["other"],
          inputs: ["local-in"],
          outputs: ["local-out"],
        },
      ],
      available_contracts: [
        { name: "refunds", inputs: ["order-id", "reason"], outputs: ["refund-id"] },
      ],
      available_operations: ["refunds"],
    };

    expect(getAvailableOperationContracts(withContracts)).toEqual([
      {
        name: "refunds",
        inputs: ["order-id", "reason"],
        outputs: ["refund-id"],
        hasContract: true,
      },
    ]);

    const fallbackOnly: Workspace = {
      id: "shop",
      name: "Shop",
      projects: ["storefront"],
      available_operations: ["notify", "refunds"],
    };
    expect(getAvailableOperationContracts(fallbackOnly)).toEqual([
      { name: "notify", inputs: [], outputs: [], hasContract: false },
      { name: "refunds", inputs: [], outputs: [], hasContract: false },
    ]);
  });
});

describe("initiativePlan public-only operation placeholders", () => {
  const contracts = new Map([
    [
      "refunds",
      { name: "refunds", inputs: ["order-id"], outputs: ["refund-id"], hasContract: true },
    ],
    ["noop-op", { name: "noop-op", inputs: [], outputs: [], hasContract: true }],
  ]);

  const payStage: StageDraft = {
    rowKey: 1,
    id: "pay",
    kind: "operation",
    project_id: "storefront",
    workflow: "",
    operation: "refunds",
    wait_for: "merged",
    on_upstream_no_changes: "skip",
    after: [],
    inputs: [{ rowKey: 10, key: "order-id", value: "ORD-1" }],
  };
  const shipStage: StageDraft = {
    rowKey: 2,
    id: "ship",
    kind: "workflow",
    project_id: "storefront",
    workflow: "release",
    operation: "",
    wait_for: "merged",
    on_upstream_no_changes: "skip",
    after: ["pay"],
    inputs: [{ rowKey: 11, key: "request", value: `Use ${"$"}{stages.pay.outputs.refund-id}` }],
  };
  const baseStages: StageDraft[] = [payStage, shipStage];

  it("allows declared public operation outputs and rejects private git fields and undeclared outputs", () => {
    expect(validateInitiativeStageInputs(baseStages, contracts)).toEqual([]);

    const privateFieldStages: StageDraft[] = [
      payStage,
      {
        ...shipStage,
        inputs: [{ rowKey: 11, key: "request", value: `Leak ${"$"}{stages.pay.merge_sha}` }],
      },
    ];
    expect(validateInitiativeStageInputs(privateFieldStages, contracts)[0]).toMatch(
      /private field "merge_sha"/i,
    );

    const undeclaredOutputStages: StageDraft[] = [
      payStage,
      {
        ...shipStage,
        inputs: [{ rowKey: 11, key: "request", value: `${"$"}{stages.pay.outputs.secret-token}` }],
      },
    ];
    expect(validateInitiativeStageInputs(undeclaredOutputStages, contracts)[0]).toMatch(
      /undeclared output "secret-token"/i,
    );

    const missingAfterStages: StageDraft[] = [
      payStage,
      {
        ...shipStage,
        after: [],
      },
    ];
    expect(validateInitiativeStageInputs(missingAfterStages, contracts)[0]).toMatch(
      /without depending on "pay" in after/i,
    );

    const undeclaredInputStages: StageDraft[] = [
      {
        ...payStage,
        inputs: [{ rowKey: 10, key: "secret-flag", value: "1" }],
      },
      shipStage,
    ];
    expect(validateInitiativeStageInputs(undeclaredInputStages, contracts)[0]).toMatch(
      /undeclared input "secret-flag"/i,
    );
  });

  it("never fabricates undeclared output tokens when an operation declares zero outputs", () => {
    const emptyShip: StageDraft = { ...shipStage, inputs: [] };
    const emptyOpStages: StageDraft[] = [
      { ...payStage, operation: "noop-op", inputs: [] },
      emptyShip,
    ];
    expect(buildUpstreamPlaceholderTokens(emptyShip, emptyOpStages, contracts)).toEqual([]);
  });
});

describe("automationRules conditions", () => {
  it("preserves source-specific conditions on roundtrip and validates wildcard scope", () => {
    const githubRule = {
      id: "gh-triage",
      source: "github" as const,
      pattern: "*",
      project: "api",
      workflow: "triage",
      enabled: true,
      conditions: {
        repository: "acme/payments",
        labels: ["bug", "urgent"],
        issue_type: "Issue",
      },
    };
    const draft = toAutomationDraft(githubRule);
    expect(validateAutomationDraft(draft, ["api"], [])).toBeNull();
    expect(toAutomationRulePayload(draft)).toEqual(githubRule);

    // Wildcard-only pattern without any condition is rejected.
    const unscopedWildcard = toAutomationDraft({
      id: "too-broad",
      source: "github",
      pattern: "*",
      project: "api",
      workflow: "triage",
      enabled: true,
    });
    expect(validateAutomationDraft(unscopedWildcard, ["api"], [])).toMatch(
      /explicit source condition/i,
    );

    // Switching github -> jira keeps labels & issueType while dropping repository.
    const switchedToJira = { ...draft, ...patchAutomationSource("jira") };
    expect(switchedToJira.repository).toBe("");
    expect(switchedToJira.labelsText).toBe("bug, urgent");
    expect(switchedToJira.issueType).toBe("Issue");
  });
});
