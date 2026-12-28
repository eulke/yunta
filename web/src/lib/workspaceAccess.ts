import type {
  Access,
  Organization,
  OrganizationListResult,
  Role,
  Workspace,
  WorkspaceWorkflowEntry,
} from "../protocol/generated";

export interface ResolvedOperationContract {
  name: string;
  inputs: string[];
  outputs: string[];
  /** True when the server projected explicit contract metadata via `available_contracts`. */
  hasContract: boolean;
}

export interface WorkspacePermissions {
  /** Can update the members and the defaults of the workspace (`can_manage`). */
  canManage: boolean;
  /** Can edit workspace configuration, operations, automations, or remove the workspace (`can_configure`). */
  canConfigure: boolean;
}

export interface ProjectAccessDecision {
  access: Access | null;
  canRun: boolean;
}

export interface OrganizationPermissions {
  /** Server administrator who can create/delete organizations and assign registered projects. */
  canCreate: boolean;
  /** Organization IDs the caller can govern (all listed orgs for server admins, owned orgs for owners). */
  managedOrgIds: Set<string>;
  canManageOrg: (orgId: string) => boolean;
  canManageTeamInOrg: (orgId: string) => boolean;
}

const PREFIXED_SUBJECTS = ["team", "group", "bridge"] as const;

/** Whom a grant names: `team:<id>`, `group:<id>` and `bridge:<name>`, and a user without a prefix. */
export function subjectKind(subject: string): (typeof PREFIXED_SUBJECTS)[number] | "user" {
  return PREFIXED_SUBJECTS.find((kind) => subject.startsWith(`${kind}:`)) ?? "user";
}

const ACCESS_RANK: Record<Access, number> = {
  read: 1,
  run: 2,
  approve: 3,
};

function capAccessByRole(access: Access, role: Role | undefined): Access | null {
  if (role === "worker" || role === "bridge_relay" || role === "deployer") return null;
  if (role === "viewer") return "read";
  if (role === "runner" && access === "approve") return "run";
  return access;
}

function maxAccess(a: Access | null, b: Access | null): Access | null {
  if (!a) return b;
  if (!b) return a;
  return ACCESS_RANK[a] >= ACCESS_RANK[b] ? a : b;
}

/**
 * Resolves management of members and defaults (`canManage`) vs full configuration/deletion
 * (`canConfigure`) for one workspace. Explicit `false` on the workspace always overrides
 * catalog-level capability.
 */
export function resolveWorkspacePermissions(
  workspace: Workspace | null | undefined,
  catalogCanManage: boolean,
): WorkspacePermissions {
  if (!workspace) {
    return { canManage: false, canConfigure: false };
  }
  const explicitManage = workspace.can_manage ?? undefined;
  const explicitConfigure = workspace.can_configure ?? undefined;

  const canConfigure = explicitConfigure ?? (explicitManage === false ? false : catalogCanManage);
  const canManage =
    explicitManage !== undefined
      ? explicitManage || canConfigure
      : (explicitConfigure ?? catalogCanManage);

  return { canManage, canConfigure };
}

/**
 * Resolves the caller's effective access and run permission on `project` inside `workspace`.
 *
 * Precedence:
 * 1. `workspace.project_access` when present (an empty object `{}` is authoritative and grants none).
 * 2. Matching `workspace.workflows` entries carrying server-computed `access` / `can_run`.
 * 3. Caller's own grants in `workspace.members` (never another user's grant, and never derived
 *    from `can_manage` or `can_configure`).
 */
export function resolveProjectAccess(
  workspace: Workspace | null | undefined,
  project: string | null | undefined,
  options?: {
    actorId?: string | undefined;
    role?: Role | undefined;
    workflows?: readonly WorkspaceWorkflowEntry[] | undefined;
    catalogCanManage?: boolean | undefined;
  },
): ProjectAccessDecision {
  if (!workspace || !project || !workspace.projects.includes(project)) {
    return { access: null, canRun: false };
  }
  const role = options?.role;
  const isViewer = role === "viewer";

  if (workspace.project_access != null) {
    const raw = workspace.project_access[project];
    if (!raw) {
      return { access: null, canRun: false };
    }
    const effective = capAccessByRole(raw, role);
    return {
      access: effective,
      canRun: !isViewer && effective !== null && effective !== "read",
    };
  }

  const projectWorkflows = (options?.workflows ?? []).filter((entry) => entry.project === project);
  if (projectWorkflows.length > 0) {
    let bestAccess: Access | null = null;
    let anyCanRun = false;
    for (const entry of projectWorkflows) {
      bestAccess = maxAccess(bestAccess, capAccessByRole(entry.access, role));
      if (entry.can_run) anyCanRun = true;
    }
    return {
      access: bestAccess,
      canRun: !isViewer && bestAccess !== null && anyCanRun,
    };
  }

  const perms = resolveWorkspacePermissions(workspace, Boolean(options?.catalogCanManage));
  const actorId = options?.actorId;
  const allMembers = workspace.members ?? [];
  const projectMembers = allMembers.filter((member) => member.project === project);
  if (projectMembers.length === 0) {
    return { access: null, canRun: false };
  }

  let matchingMembers: typeof projectMembers;
  if (actorId) {
    matchingMembers = projectMembers.filter((member) => member.subject === actorId);
  } else if (perms.canManage || perms.canConfigure) {
    // Manager payloads contain all users' grants; without caller identity, fail closed.
    return { access: null, canRun: false };
  } else {
    // Non-manager payloads are redacted by the server to a single individual actor subject.
    const [subject, ...others] = new Set(allMembers.map((member) => member.subject));
    const isOneUser =
      subject !== undefined && others.length === 0 && subjectKind(subject) === "user";
    matchingMembers = isOneUser ? projectMembers : [];
  }

  let strongest: Access | null = null;
  for (const grant of matchingMembers) {
    strongest = maxAccess(strongest, capAccessByRole(grant.access, role));
  }
  return {
    access: strongest,
    canRun: !isViewer && strongest !== null && strongest !== "read",
  };
}

/**
 * Returns published operation contracts available to `workspace` as a consumer, reading only
 * from `workspace.available_contracts` with fallback to `workspace.available_operations`.
 */
export function getAvailableOperationContracts(
  workspace: Workspace | null | undefined,
): ResolvedOperationContract[] {
  if (!workspace) return [];

  if (Array.isArray(workspace.available_contracts)) {
    const byName = new Map<string, ResolvedOperationContract>();
    for (const entry of workspace.available_contracts) {
      if (!entry.name) continue;
      byName.set(entry.name, {
        name: entry.name,
        inputs: Array.from(new Set((entry.inputs ?? []).filter(Boolean))),
        outputs: Array.from(new Set((entry.outputs ?? []).filter(Boolean))),
        hasContract: true,
      });
    }
    return Array.from(byName.values()).sort((a, b) => a.name.localeCompare(b.name));
  }

  const names = Array.from(new Set((workspace.available_operations ?? []).filter(Boolean))).sort();
  return names.map((name) => ({
    name,
    inputs: [],
    outputs: [],
    hasContract: false,
  }));
}

/**
 * Resolves server-admin vs organization-owner permissions from `organization.list`.
 */
export function resolveOrganizationPermissions(
  result: OrganizationListResult | null | undefined,
  isError = false,
): OrganizationPermissions {
  if (!result || isError) {
    const empty = new Set<string>();
    return {
      canCreate: false,
      managedOrgIds: empty,
      canManageOrg: () => false,
      canManageTeamInOrg: () => false,
    };
  }
  const canCreate = result.can_create ?? result.can_manage;

  const managedOrgIds = new Set<string>();
  if (canCreate) {
    for (const org of result.items) {
      managedOrgIds.add(org.id);
    }
  } else if (Array.isArray(result.managed_ids)) {
    for (const id of result.managed_ids) {
      if (id) managedOrgIds.add(id);
    }
  } else if (result.can_manage) {
    for (const org of result.items) {
      managedOrgIds.add(org.id);
    }
  }

  return {
    canCreate,
    managedOrgIds,
    canManageOrg: (orgId: string) => canCreate || managedOrgIds.has(orgId),
    canManageTeamInOrg: (orgId: string) => canCreate || managedOrgIds.has(orgId),
  };
}

/** Filters `organizations` to those the caller can govern (all for server admins, owned only for owners). */
export function managedOrganizations(
  organizations: readonly Organization[],
  perms: OrganizationPermissions,
): Organization[] {
  if (perms.canCreate) return [...organizations];
  return organizations.filter((org) => perms.managedOrgIds.has(org.id));
}
