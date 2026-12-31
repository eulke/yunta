import { expect, it } from "vitest";
import { AgentProfileSettings, NEW_PROFILE, profileNamed } from "./agentProfileSettings";
import { editedAgentProfiles, formOf } from "./pickerScript";

const builder = profileNamed("builder");

it("keeps a new profile's identity through name and model changes until Save", () => {
  const settings = new AgentProfileSettings(null);
  const personality = "Quote the source.\n  Keep {{task}} literal.";
  settings.act({ kind: "add_agent_profile" });
  settings.act({ kind: "name_agent_profile", name: "draft" });
  const draft = settings.act({
    kind: "set_identity",
    profile: NEW_PROFILE,
    icon: "cat",
    personality,
  });
  expect(draft.edits).toEqual([]);
  expect(settings.canSave()).toBe(false);
  settings.act({ kind: "open_model", profile: NEW_PROFILE });
  settings.act({
    kind: "picker",
    action: { kind: "pick", picks: { provider: "codex", rule: { kind: "provider_default" } } },
  });
  settings.act({ kind: "name_agent_profile", name: "writer" });
  settings.formRead(formOf({}, {}));
  expect(settings.canSave()).toBe(true);
  expect(settings.profiles()[0]).toMatchObject({ profile: NEW_PROFILE, icon: "cat", personality });
  const { edits } = settings.act({ kind: "create_agent_profile" });
  const saved = editedAgentProfiles({}, edits);
  expect(saved).toEqual({ writer: { provider: "codex", icon: "cat", personality } });
  settings.formRead(formOf({}, saved));
  expect(settings.profiles()[0]).toMatchObject({
    profile: profileNamed("writer"),
    icon: "cat",
    personality,
  });
  expect(settings.act({ kind: "create_agent_profile" }).edits).toEqual([]);
});

it("writes only the changed keys and clears both fields on reset", () => {
  const settings = new AgentProfileSettings(null);
  const other = { provider: "claude", model: "auto", fallback: ["codex/auto"] };
  const written = { builder: { ...other, icon: "owl", personality: "Think." } };
  settings.formRead(formOf({}, written));
  const edit = {
    kind: "set_identity",
    profile: builder,
    icon: "owl",
    personality: '  Explain: why?\n  Check #1 and "two".  ',
  } as const;
  const { edits } = settings.act(edit);
  const personality = 'Explain: why?\n  Check #1 and "two".';
  expect(edits).toEqual([
    { op: "set", path: ["agent_profiles", "builder", "personality"], value: personality },
  ]);
  const saved = editedAgentProfiles(written, edits);
  settings.formRead(formOf({}, saved));
  expect(settings.profiles()[0]).toMatchObject({ icon: "owl", personality });
  expect(settings.act(edit).edits).toEqual([]);
  const reset = settings.act({ ...edit, icon: null, personality: " \n\t " });
  expect(reset.edits).toEqual([
    { op: "unset", path: ["agent_profiles", "builder", "icon"] },
    { op: "unset", path: ["agent_profiles", "builder", "personality"] },
  ]);
  expect(editedAgentProfiles(saved, reset.edits)).toEqual({ builder: other });
});

it("copies an inherited profile only on change and restores it when the override goes", () => {
  const settings = new AgentProfileSettings(null);
  const other = { provider: "claude", model: "opus", effort: "high", fallback: ["codex/auto"] };
  const inherited = { builder: { ...other, icon: "fox", personality: "Think." } };
  settings.formRead(formOf({ inherited }, {}));
  const original = settings.profiles();
  const edit = {
    kind: "set_identity",
    profile: builder,
    icon: "fox",
    personality: " Think. ",
  } as const;
  expect(settings.act(edit).edits).toEqual([]);
  expect(settings.profiles()[0]?.inherited).toBe(true);
  const { edits } = settings.act({ ...edit, icon: null });
  expect(edits).toEqual([
    { op: "set", path: ["agent_profiles", "builder"], value: { ...other, personality: "Think." } },
  ]);
  settings.formRead(formOf({ inherited }, editedAgentProfiles({}, edits)));
  expect(settings.profiles()[0]).toMatchObject({
    inherited: false,
    icon: null,
    personality: "Think.",
  });
  settings.act({ kind: "remove_agent_profile", profile: "builder" });
  expect(settings.profiles()).toEqual(original);
});

it("uses the named fallback's own icon and the holder's icon for an inline model", () => {
  const settings = new AgentProfileSettings(null);
  settings.formRead(
    formOf(
      {},
      {
        builder: {
          provider: "claude",
          icon: "robot",
          fallback: ["reviewer", "codex/auto", "missing"],
        },
        reviewer: { provider: "codex", icon: "fox" },
        writer: { provider: "codex", icon: "owl" },
      },
    ),
  );
  settings.act({ kind: "open_fallbacks", profile: "builder" });
  const list = settings.openView(0);
  if (list?.kind !== "fallbacks") throw new Error("the fallback list is closed");
  expect(list.others.map(({ icon }) => icon)).toEqual(["owl"]);
  expect(list.entries.map(({ icon }) => icon)).toEqual(["fox", "robot", null]);
});

it("ignores stale identity edits when the form renames an agent profile", () => {
  const settings = new AgentProfileSettings(null);
  const entry = { provider: "codex", icon: "sprout", personality: "Read first." };
  settings.formRead(formOf({}, { draft: entry }));
  const stale = {
    kind: "set_identity",
    profile: profileNamed("draft"),
    icon: null,
    personality: "",
  } as const;
  settings.formRead(formOf({}, { writer: entry }));
  expect(settings.act(stale).edits).toEqual([]);
  expect(settings.profiles().map(({ name }) => name)).toEqual(["writer"]);
  const next = settings.act({
    kind: "set_identity",
    profile: profileNamed("writer"),
    icon: "wizard",
    personality: entry.personality,
  });
  expect(next.edits).toEqual([
    { op: "set", path: ["agent_profiles", "writer", "icon"], value: "wizard" },
  ]);
});

it("keeps the full draft editable until the form accepts a correction", () => {
  const settings = new AgentProfileSettings(null);
  const written = { builder: { provider: "claude" } };
  settings.formRead(formOf({}, written));
  const edit = {
    kind: "set_identity",
    profile: builder,
    icon: null,
    personality: "a".repeat(2001),
  } as const;
  settings.act(edit);
  expect(settings.profiles()[0]?.personality).toBe(edit.personality);
  const { edits } = settings.act({ ...edit, personality: "Check first." });
  expect(editedAgentProfiles(written, edits)).toEqual({
    builder: { provider: "claude", personality: "Check first." },
  });
});
