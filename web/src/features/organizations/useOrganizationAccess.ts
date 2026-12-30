import { resolveOrganizationPermissions } from "../../lib/workspaceAccess";
import { useOrganizations } from "../../protocol/queries";

/** A grant may outlive the organization it names. Only link to settings for a live one. */
export function useOrganizationAccess(enabled = true) {
  const query = useOrganizations(enabled);
  const permissions = resolveOrganizationPermissions(
    enabled ? query.data : undefined,
    query.isError,
  );
  const organizations = query.data?.items ?? [];
  const canManage = organizations.some(({ id }) => permissions.canManageOrg(id));
  return {
    query,
    organizations,
    permissions,
    canManage,
    workspaceAction: canManage
      ? "Organizations & teams"
      : permissions.canCreate
        ? "Create organization"
        : null,
  };
}
