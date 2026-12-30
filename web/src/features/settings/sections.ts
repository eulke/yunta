export const settingsSections = [
  {
    group: "General",
    links: [
      ["access", "Connection & access"],
      ["appearance", "Appearance"],
    ],
  },
  {
    group: "Configuration",
    links: [
      ["person", "Person"],
      ["project", "Project"],
      ["organization", "Organization"],
    ],
  },
  {
    group: "Integrations",
    links: [
      ["connectors", "Connectors"],
      ["accounts", "Linked accounts"],
    ],
  },
] as const;

export type SettingsScope = (typeof settingsSections)[number]["links"][number][0];

export function settingsScope(value: string): SettingsScope {
  for (const { links } of settingsSections) {
    for (const [scope] of links) if (scope === value) return scope;
  }
  return "person";
}
