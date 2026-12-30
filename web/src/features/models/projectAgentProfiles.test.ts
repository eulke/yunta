import { describe, expect, it } from "vitest";
import type { Config, ProviderModelsView } from "../../protocol/generated";
import { changedLists, PICKER_SCRIPT } from "./pickerScript";
import { ProjectAgentProfiles } from "./projectAgentProfiles";

const AGENT_PROFILES: Config["agent_profiles"] = {
  builder: { provider: "claude", model: "opus", effort: "high" },
  twin: { provider: "claude", model: "claude-opus-5-6" },
  triage: { provider: "claude", model: "claude-haiku-5-5" },
  own: { provider: "antigravity" },
  team: { provider: "work", model: "claude-opus-9" },
};

function project(name: string | null, lists: ProviderModelsView[] = PICKER_SCRIPT.lists) {
  const profiles = new ProjectAgentProfiles(name, {
    agent_profiles: AGENT_PROFILES,
    providers: { work: { cli: "claude" } },
  });
  const asked = profiles.shown();
  if (asked) profiles.modelsListed(asked, lists);
  return profiles;
}

describe("the profiles of a project, for who writes a workflow", () => {
  it("suggests exact models for a role from the CLI's list, even under a local name", () => {
    const lists = changedLists(PICKER_SCRIPT.lists, PICKER_SCRIPT.now, {
      claude: { profile: "work", refused: ["claude-opus-5-6"] },
    });
    expect(project(null, []).modelsFor("claude")).toEqual([]);
    const models = project(null, lists)
      .modelsFor("claude")
      .map(({ id }) => id);
    expect(models).toContain("claude-sonnet-5-6");
    expect(models).not.toContain("claude-opus-5-6");
    expect(models).not.toContain("gpt-6.3-astra");
  });

  it("say their rule and what they run today", () => {
    const says = (name: string) => {
      const profile = project(null).find(name);
      return profile && [profile.cli, profile.provider, profile.rule, profile.runs];
    };
    expect(says("builder")).toEqual([
      "claude",
      "Claude Code",
      "Latest Opus · High",
      "Opus 5.6 · High",
    ]);
    expect(says("triage")?.slice(2)).toEqual(["Haiku 5.5 · Medium", "Haiku 5.5 · Medium"]);
    // Antigravity does not say what it runs by default.
    expect(says("own")?.slice(1)).toEqual([
      "Antigravity",
      "Antigravity default",
      "Antigravity default",
    ]);
    // A version nobody lists is what the rule says it is.
    expect(says("team")).toEqual(["claude", "Claude Code (work)", "Opus 9", "Opus 9"]);
    expect(says("reviewer")).toBeNull();
    expect(
      project(null)
        .all()
        .map(({ name }) => name),
    ).toEqual(["builder", "own", "team", "triage", "twin"]);
  });

  it("name each model once and the project in the hint", () => {
    const payments = project("payments-api");
    expect(payments.hint(["builder"])).toBe(
      "In payments-api it runs Opus 5.6. Another project can use other models without touching this workflow.",
    );
    const starts = (names: string[]) => payments.hint(names)?.split(". Another")[0];
    expect(starts(["builder", "triage"])).toBe("In payments-api they run Opus 5.6 and Haiku 5.5");
    expect(starts(["builder", "twin", "triage", "own"])).toBe(
      "In payments-api they run Opus 5.6, Haiku 5.5 and Antigravity default",
    );
    expect(starts(["builder", "twin"])).toBe("In payments-api they run Opus 5.6");
    expect(payments.hint(["reviewer"])).toBeNull();
    expect(project(null).hint(["builder"])).toMatch(/^In this project it runs Opus 5.6/);
  });

  it("say their rule while nobody said what their providers have", () => {
    const profiles = project(null, []);
    expect(profiles.find("builder")).toMatchObject({
      cli: "claude",
      provider: "Claude Code",
      rule: "Latest Opus · High",
      runs: "Latest Opus · High",
    });
  });
});
