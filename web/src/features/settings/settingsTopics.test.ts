import { describe, expect, it } from "vitest";
import { sectionSurface, topicOf, topicsFor } from "./settingsTopics";

describe("settings topics", () => {
  it("gives every section a single destination across configuration layers", () => {
    const project = [
      "General",
      "Limits",
      "Environment",
      "Permissions",
      "Commands",
      "Workspace",
      "Other settings",
    ];
    const agents = ["Agent profiles", "Workflow roles", "Providers", "Prices", "Side chat"];
    expect(project.every((name) => sectionSurface(name) === "general")).toBe(true);
    expect(agents.every((name) => sectionSurface(name) === "execution")).toBe(true);
    expect(sectionSurface("Delivery")).toBe("delivery");
    expect(topicsFor(project).map((t) => t.label)).toEqual([
      "General",
      "Commands",
      "Environment",
      "Permissions",
      "Limits",
    ]);
    expect(topicsFor(agents).map((t) => t.label)).toEqual([
      "Agent profiles",
      "Workflow roles",
      "Providers",
      "Side chat",
    ]);
  });

  it("keeps a search hit and a validation jump in the tab that owns the field", () => {
    expect(topicOf("Workspace")).toBe("environment");
    expect(topicOf("Prices")).toBe("providers");
    expect(topicOf("Other settings")).toBe("general");
    expect(topicOf("Workflow roles")).toBe("roles");
    expect(topicOf("An unfamiliar section")).toBe("general");
    expect(topicsFor(["Limits"]).map((t) => t.key)).toEqual(["limits"]);
  });
});
