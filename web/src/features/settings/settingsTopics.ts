/** The daemon groups fields for validation. A page may show several groups together. */
export const topics = [
  { key: "general", label: "General", surface: "general", sections: ["General", "Other settings"] },
  { key: "commands", label: "Commands", surface: "general", sections: ["Commands"] },
  {
    key: "environment",
    label: "Environment",
    surface: "general",
    sections: ["Workspace", "Environment"],
  },
  { key: "permissions", label: "Permissions", surface: "general", sections: ["Permissions"] },
  { key: "limits", label: "Limits", surface: "general", sections: ["Limits"] },
  { key: "profiles", label: "Agent profiles", surface: "execution", sections: ["Agent profiles"] },
  { key: "roles", label: "Workflow roles", surface: "execution", sections: ["Workflow roles"] },
  { key: "providers", label: "Providers", surface: "execution", sections: ["Providers", "Prices"] },
  { key: "chat", label: "Side chat", surface: "execution", sections: ["Side chat"] },
  { key: "delivery", label: "Delivery", surface: "delivery", sections: ["Delivery"] },
] as const;

export type SettingsTopic = (typeof topics)[number];
export type SettingsSurface = SettingsTopic["surface"];

function owner(section: string) {
  return topics.find((t) => t.sections.some((name) => name === section)) ?? topics[0];
}

export function topicOf(section: string) {
  return owner(section).key;
}

export function sectionSurface(section: string) {
  return owner(section).surface;
}

/** A project keeps its exceptions together in one draft. Direct links into
 * profiles, roles and providers open the corresponding section of Agents. */
export function topicsFor(sections: string[], combined = false) {
  const available = new Set(sections.map(topicOf));
  const visible = topics.filter((t) => available.has(t.key));
  const agents = visible.filter((t) => t.surface === "execution");
  return visible.flatMap(
    (
      topic,
    ): Array<{
      key: SettingsTopic["key"];
      label: string;
      sections: readonly string[];
      related: string[];
    }> => {
      if (!combined || topic.surface !== "execution") return [{ ...topic, related: [] }];
      return topic === agents[0]
        ? [
            {
              key: topic.key,
              label: "Agents",
              related: agents.map((t) => t.key),
              sections: agents.flatMap((t) => [...t.sections]),
            },
          ]
        : [];
    },
  );
}
