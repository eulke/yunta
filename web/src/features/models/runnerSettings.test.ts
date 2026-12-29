import { expect, it } from "vitest";
import { editedRunners, formOf } from "./pickerScript";
import { NEW_RUNNER, RunnerSettings, runnerNamed } from "./runnerSettings";

const builder = runnerNamed("builder");

it("keeps a new runner's identity through name and model changes until Save", () => {
  const settings = new RunnerSettings(null);
  const personality = "Quote the source.\n  Keep {{task}} literal.";
  settings.act({ kind: "add_runner" });
  settings.act({ kind: "name_runner", name: "draft" });
  const draft = settings.act({
    kind: "set_identity",
    runner: NEW_RUNNER,
    icon: "cat",
    personality,
  });
  expect(draft.edits).toEqual([]);
  expect(settings.canSave()).toBe(false);
  settings.act({ kind: "open_model", runner: NEW_RUNNER });
  settings.act({
    kind: "picker",
    action: { kind: "pick", picks: { provider: "codex", rule: { kind: "provider_default" } } },
  });
  settings.act({ kind: "name_runner", name: "writer" });
  settings.formRead(formOf({}, {}));
  expect(settings.canSave()).toBe(true);
  expect(settings.runners()[0]).toMatchObject({ runner: NEW_RUNNER, icon: "cat", personality });
  const { edits } = settings.act({ kind: "create_runner" });
  const saved = editedRunners({}, edits);
  expect(saved).toEqual({ writer: { provider: "codex", icon: "cat", personality } });
  settings.formRead(formOf({}, saved));
  expect(settings.runners()[0]).toMatchObject({
    runner: runnerNamed("writer"),
    icon: "cat",
    personality,
  });
  expect(settings.act({ kind: "create_runner" }).edits).toEqual([]);
});

it("writes only the changed keys and clears both fields on reset", () => {
  const settings = new RunnerSettings(null);
  const other = { provider: "claude", model: "auto", fallback: ["codex/auto"] };
  const written = { builder: { ...other, icon: "owl", personality: "Think." } };
  settings.formRead(formOf({}, written));
  const edit = {
    kind: "set_identity",
    runner: builder,
    icon: "owl",
    personality: '  Explain: why?\n  Check #1 and "two".  ',
  } as const;
  const { edits } = settings.act(edit);
  const personality = 'Explain: why?\n  Check #1 and "two".';
  expect(edits).toEqual([
    { op: "set", path: ["runners", "builder", "personality"], value: personality },
  ]);
  const saved = editedRunners(written, edits);
  settings.formRead(formOf({}, saved));
  expect(settings.runners()[0]).toMatchObject({ icon: "owl", personality });
  expect(settings.act(edit).edits).toEqual([]);
  const reset = settings.act({ ...edit, icon: null, personality: " \n\t " });
  expect(reset.edits).toEqual([
    { op: "unset", path: ["runners", "builder", "icon"] },
    { op: "unset", path: ["runners", "builder", "personality"] },
  ]);
  expect(editedRunners(saved, reset.edits)).toEqual({ builder: other });
});

it("copies an inherited runner only on change and restores it when the override goes", () => {
  const settings = new RunnerSettings(null);
  const other = { provider: "claude", model: "opus", effort: "high", fallback: ["codex/auto"] };
  const inherited = { builder: { ...other, icon: "fox", personality: "Think." } };
  settings.formRead(formOf({ inherited }, {}));
  const original = settings.runners();
  const edit = {
    kind: "set_identity",
    runner: builder,
    icon: "fox",
    personality: " Think. ",
  } as const;
  expect(settings.act(edit).edits).toEqual([]);
  expect(settings.runners()[0]?.inherited).toBe(true);
  const { edits } = settings.act({ ...edit, icon: null });
  expect(edits).toEqual([
    { op: "set", path: ["runners", "builder"], value: { ...other, personality: "Think." } },
  ]);
  settings.formRead(formOf({ inherited }, editedRunners({}, edits)));
  expect(settings.runners()[0]).toMatchObject({
    inherited: false,
    icon: null,
    personality: "Think.",
  });
  settings.act({ kind: "remove_runner", runner: "builder" });
  expect(settings.runners()).toEqual(original);
});

it("uses the named fallback's own icon and the holder's icon for an inline model", () => {
  const settings = new RunnerSettings(null);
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
  settings.act({ kind: "open_fallbacks", runner: "builder" });
  const list = settings.openView(0);
  if (list?.kind !== "fallbacks") throw new Error("the fallback list is closed");
  expect(list.others.map(({ icon }) => icon)).toEqual(["owl"]);
  expect(list.entries.map(({ icon }) => icon)).toEqual(["fox", "robot", null]);
});

it("ignores stale identity edits when the form renames a runner", () => {
  const settings = new RunnerSettings(null);
  const entry = { provider: "codex", icon: "sprout", personality: "Read first." };
  settings.formRead(formOf({}, { draft: entry }));
  const stale = {
    kind: "set_identity",
    runner: runnerNamed("draft"),
    icon: null,
    personality: "",
  } as const;
  settings.formRead(formOf({}, { writer: entry }));
  expect(settings.act(stale).edits).toEqual([]);
  expect(settings.runners().map(({ name }) => name)).toEqual(["writer"]);
  const next = settings.act({
    kind: "set_identity",
    runner: runnerNamed("writer"),
    icon: "wizard",
    personality: entry.personality,
  });
  expect(next.edits).toEqual([{ op: "set", path: ["runners", "writer", "icon"], value: "wizard" }]);
});

it("keeps the full draft editable until the form accepts a correction", () => {
  const settings = new RunnerSettings(null);
  const written = { builder: { provider: "claude" } };
  settings.formRead(formOf({}, written));
  const edit = {
    kind: "set_identity",
    runner: builder,
    icon: null,
    personality: "a".repeat(2001),
  } as const;
  settings.act(edit);
  expect(settings.runners()[0]?.personality).toBe(edit.personality);
  const { edits } = settings.act({ ...edit, personality: "Check first." });
  expect(editedRunners(written, edits)).toEqual({
    builder: { provider: "claude", personality: "Check first." },
  });
});
