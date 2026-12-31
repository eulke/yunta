const settingsSections = [
  {
    group: "Configuration",
    links: [
      ["projects", "Projects"],
      ["execution", "Agents"],
      ["delivery", "Delivery"],
    ],
  },
  {
    group: "Integrations",
    links: [
      ["connectors", "Connectors"],
      ["accounts", "Linked accounts"],
    ],
  },
  {
    group: "Preferences",
    links: [
      ["person", "This computer"],
      ["access", "Connection & access"],
      ["appearance", "Appearance"],
    ],
  },
  {
    group: "Administration",
    links: [
      ["organization", "Organization"],
      ["policy", "Server policy"],
    ],
  },
] as const;

type SettingsLink = (typeof settingsSections)[number]["links"][number];
type Destination = SettingsLink[0];

export type SettingsAccess = {
  canManageOrganization: boolean;
  canLink: boolean;
  serverAdmin: boolean;
  local?: boolean;
};

/** The menu and the command palette expose the same pages. */
export function visibleSettings(access: SettingsAccess) {
  const visible = ([key]: SettingsLink) => {
    switch (key) {
      case "organization":
        return access.canManageOrganization;
      case "person":
        return access.local && access.serverAdmin;
      case "policy":
        return access.serverAdmin;
      case "accounts":
        return access.canLink;
      default:
        return true;
    }
  };
  return settingsSections
    .map(({ group, links }) => ({ group, links: links.filter(visible) }))
    .filter(({ links }) => links.length);
}

export type SettingsScope = Destination | "project";

export function settingsScope(value: string): SettingsScope {
  if (value === "project") return "project";
  for (const { links } of settingsSections) {
    for (const [scope] of links) if (scope === value) return scope;
  }
  return "projects";
}
