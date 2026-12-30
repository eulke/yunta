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
      ["project", "Project"],
      ["execution", "Agents"],
      ["delivery", "Delivery"],
      ["person", "Personal defaults"],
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

export type SettingsScope = (typeof settingsSections)[number]["links"][number][0] | "policy";

export function settingsScope(value: string): SettingsScope {
  if (value === "policy") return "policy";
  for (const { links } of settingsSections) {
    for (const [scope] of links) if (scope === value) return scope;
  }
  return "project";
}
