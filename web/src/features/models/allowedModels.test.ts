import { describe, expect, it } from "vitest";
import type { Model, ProviderModelsView } from "../../protocol/generated";
import { type Allowance, AllowedModels, type ModelLimits } from "./allowedModels";
import { PICKER_SCRIPT } from "./pickerScript";

const [CLAUDE, CODEX, ANTIGRAVITY] = PICKER_SCRIPT.lists as [
  ProviderModelsView,
  ProviderModelsView,
  ProviderModelsView,
];
/** A profile that runs Claude Code. */
const TEAM: ProviderModelsView = {
  ...CLAUDE,
  provider: "team",
  provider_name: "Claude Code (team)",
};
/** An agent whose IDs have a slash. */
const LAB: ProviderModelsView = {
  ...CODEX,
  provider: "agent",
  provider_name: "agent",
  cli: null,
  default_model: null,
  models: [
    { id: "lab/one", name: "lab/one", family: { id: "lab/one", name: "lab/one" }, latest: true },
  ],
};
const EVERY = [CLAUDE, CODEX, ANTIGRAVITY];
/** An agent of another project, which no list here has. */
const ACME: ProviderModelsView = { ...LAB, provider: "acme", provider_name: "acme" };
/** A version that no list had when the policy was signed. */
const LATER: Model = {
  id: "claude-opus-5-7",
  name: "Opus 5.7",
  version: "5.7",
  family: { id: "opus", name: "Opus" },
  latest: true,
  efforts: [],
};

const NO_LIMIT: ModelLimits = { providers_allow: [], models_allow: [] };

function read(limits: Partial<ModelLimits>, lists: ProviderModelsView[] = EVERY): AllowedModels {
  const allowed = new AllowedModels({ ...NO_LIMIT, ...limits });
  const asked = allowed.shown();
  if (asked) allowed.modelsListed(asked, lists);
  return allowed;
}

/** What each provider allows: `all`, `none`, or the names that are checked. */
function said(allowed: AllowedModels): Record<string, string> {
  return Object.fromEntries(
    allowed.providers().map(({ provider, allowance, rows }) => [
      provider,
      allowance === "some"
        ? rows
            .filter(({ on }) => on)
            .map(({ name }) => name)
            .join(", ")
        : allowance,
    ]),
  );
}

/** Whether the engine lets `model` of `list` run under `limits`. `null` is a default nobody knows. */
function runs(limits: ModelLimits, { provider, cli }: ProviderModelsView, model: Model | null) {
  const { providers_allow: providers, models_allow: models } = limits;
  if (providers.length > 0 && !providers.includes(provider)) return false;
  if (models.length === 0) return true;
  return models.some((entry) => {
    const slash = entry.indexOf("/");
    const of = slash < 0 ? null : entry.slice(0, slash);
    const isProgram = EVERY.some((list) => list.cli === of);
    if (of !== null && of !== (isProgram ? cli : provider)) return false;
    const named = entry.slice(slash + 1);
    return named === "*" || named === model?.id || named === model?.family.id;
  });
}

/** Every model `limits` lets run, by the provider it is of. */
function letsRun(limits: ModelLimits, lists: ProviderModelsView[]): Record<string, string[]> {
  return Object.fromEntries(
    lists.map((list) => [
      list.provider,
      [null, ...list.models]
        .filter((model) => runs(limits, list, model))
        .map((model) => model?.id ?? "an unknown default"),
    ]),
  );
}

describe("the models an organization allows", () => {
  it("are read by provider from the entries of its policy", () => {
    for (const [limits, by] of [
      [{}, { claude: "all", codex: "all", antigravity: "all" }],
      [{ providers_allow: ["claude"] }, { claude: "all", codex: "none", antigravity: "none" }],
      [{ models_allow: ["*"] }, { claude: "all", codex: "all", antigravity: "all" }],
      [
        { models_allow: ["claude/opus", "codex/*"] },
        { claude: "Every Opus, Opus 5.6, Opus 5.5", codex: "all", antigravity: "none" },
      ],
      [
        { models_allow: ["claude-sonnet-5-6", "gpt-6.2-astra"] },
        { claude: "Sonnet 5.6", codex: "GPT 6.2 Astra", antigravity: "none" },
      ],
      [
        { providers_allow: ["codex"], models_allow: ["claude/opus", "codex/gpt-6.2-sol"] },
        { claude: "none", codex: "GPT 6.2 Sol", antigravity: "none" },
      ],
    ] as const) {
      expect(said(read(limits as Partial<ModelLimits>)), JSON.stringify(limits)).toEqual(by);
    }
  });

  it("are the ones a provider lists, by name and family, and the ones it lists no more", () => {
    const allowed = read({ models_allow: ["claude/claude-haiku-5-5", "claude/claude-opus-4"] });
    expect(allowed.providers()[0]?.rows).toEqual([
      { text: "claude-opus-5-6", name: "Opus 5.6", detail: null, on: false, held: false },
      { text: "claude-opus-5-5", name: "Opus 5.5", detail: null, on: false, held: false },
      { text: "claude-sonnet-5-6", name: "Sonnet 5.6", detail: null, on: false, held: false },
      { text: "claude-haiku-5-5", name: "Haiku 5.5", detail: null, on: true, held: false },
      { text: "claude-haiku-4-5", name: "Haiku 4.5", detail: null, on: false, held: false },
      {
        text: "claude-opus-4",
        name: "Opus 4",
        detail: "not in its list",
        on: true,
        held: false,
      },
    ]);
    allowed.toggle("claude", "claude-opus-4");
    expect(allowed.providers()[0]?.rows[5]).toMatchObject({ name: "Opus 4", on: false });
  });

  // The daemon puts first the newest version that is allowed, which a person changes right here.
  it("go from the newest version to the oldest, whichever is allowed", () => {
    const [opus, sonnet, haiku, opus55] = CLAUDE.models as [Model, Model, Model, Model];
    const opus510 = { ...LATER, id: "claude-opus-5-10", name: "Opus 5.10", version: "5.10" };
    const models = [
      { ...opus55, latest: true },
      sonnet,
      haiku,
      { ...opus, latest: false },
      { ...opus510, latest: false },
    ];
    const allowed = read({ models_allow: ["claude/claude-opus-5-5"] }, [{ ...CLAUDE, models }]);
    expect(allowed.providers()[0]?.rows.map(({ name }) => name)).toEqual([
      "Opus 5.10",
      "Opus 5.6",
      "Opus 5.5",
      "Sonnet 5.6",
      "Haiku 5.5",
    ]);
  });

  it("are written as an entry for each model, or one for all of a provider", () => {
    const allowed = read({});
    allowed.allow("codex", "some");
    expect(said(allowed)).toMatchObject({ codex: "GPT 6.3 Astra, GPT 6.2 Astra, GPT 6.2 Sol" });
    allowed.toggle("codex", "gpt-6.2-sol");
    allowed.toggle("codex", "gpt-6.2-astra");
    expect(allowed.limits()).toEqual({
      providers_allow: [],
      models_allow: ["claude/*", "codex/gpt-6.3-astra", "antigravity/*"],
    });
    allowed.allow("antigravity", "none");
    expect(allowed.limits()).toEqual({
      providers_allow: [],
      models_allow: ["claude/*", "codex/gpt-6.3-astra"],
    });
    allowed.allow("codex", "all");
    expect(allowed.limits()).toEqual({
      providers_allow: [],
      models_allow: ["claude/*", "codex/*"],
    });
    allowed.allow("codex", "some");
    expect(said(allowed), "what was checked comes back").toMatchObject({ codex: "GPT 6.3 Astra" });
  });

  it("go on running when a provider goes from all to some, and only what comes out later waits", () => {
    for (const limits of [
      {},
      { models_allow: ["*"] },
      { models_allow: ["claude/*", "claude/claude-opus-5-5", "codex/*"] },
    ]) {
      const allowed = read(limits);
      expect(runs(allowed.limits(), CLAUDE, LATER)).toBe(true);
      allowed.allow("claude", "some");
      const what = JSON.stringify(allowed.limits());
      expect(letsRun(allowed.limits(), [CLAUDE]).claude, what).toEqual(
        CLAUDE.models.map(({ id }) => id),
      );
      expect(runs(allowed.limits(), CLAUDE, LATER), what).toBe(false);
    }
  });

  it("have a row for a family that was signed, which holds its versions until it is taken out", () => {
    const signed = ["claude/opus", "claude/claude-opus-5-5", "claude/claude-haiku-5-5"];
    const allowed = read({ models_allow: signed });
    const rows = () => allowed.providers()[0]?.rows ?? [];
    expect(rows()).toEqual([
      { text: "opus", name: "Every Opus", detail: "new versions too", on: true, held: false },
      { text: "claude-opus-5-6", name: "Opus 5.6", detail: null, on: true, held: true },
      { text: "claude-opus-5-5", name: "Opus 5.5", detail: null, on: true, held: true },
      { text: "claude-sonnet-5-6", name: "Sonnet 5.6", detail: null, on: false, held: false },
      { text: "claude-haiku-5-5", name: "Haiku 5.5", detail: null, on: true, held: false },
      { text: "claude-haiku-4-5", name: "Haiku 4.5", detail: null, on: false, held: false },
    ]);
    allowed.toggle("claude", "claude-opus-5-6");
    allowed.toggle("claude", "claude-opus-5-5");
    expect(allowed.limits().models_allow, "no version goes out alone").toEqual(signed);
    allowed.toggle("claude", "claude-sonnet-5-6");
    expect(allowed.limits().models_allow).toEqual([...signed, "claude/claude-sonnet-5-6"]);
    expect(runs(allowed.limits(), CLAUDE, LATER)).toBe(true);
    allowed.toggle("claude", "claude-sonnet-5-6");

    allowed.toggle("claude", "opus");
    expect(allowed.limits().models_allow).toEqual([
      "claude/claude-opus-5-5",
      "claude/claude-haiku-5-5",
    ]);
    expect(said(allowed).claude, "each version as its own entry says").toBe("Opus 5.5, Haiku 5.5");
    expect(rows()[0]).toMatchObject({ name: "Every Opus", on: false });
    allowed.toggle("claude", "claude-opus-5-5");
    expect(allowed.limits().models_allow).toEqual(["claude/claude-haiku-5-5"]);
  });

  it("say so when a model has no version in its ID, because its later versions run too", () => {
    const allowed = read({ models_allow: ["antigravity/gemini-carbon"] }, [ANTIGRAVITY, LAB]);
    allowed.allow("agent", "some");
    const details = allowed
      .providers()
      .map(({ rows }) => Object.fromEntries(rows.map(({ name, detail }) => [name, detail])));
    expect(details).toEqual([
      { "Gemini 4 Neon": null, "Gemini 3 Neon": null, "Gemini Carbon": "new versions too" },
      // The ID of an agent Yunta knows nothing about says no family, only itself.
      { "lab/one": null },
    ]);
    const later = {
      ...LATER,
      id: "gemini-5-carbon",
      name: "Gemini 5 Carbon",
      family: { id: "gemini-carbon", name: "Gemini Carbon" },
    };
    expect(runs(allowed.limits(), ANTIGRAVITY, later)).toBe(true);
  });

  it("offer no family that nobody signed", () => {
    const allowed = read({ models_allow: ["claude/opus"] });
    allowed.allow("codex", "all");
    allowed.allow("codex", "some");
    allowed.allow("antigravity", "all");
    allowed.allow("antigravity", "some");
    const [, codex, antigravity] = allowed.providers();
    expect(codex?.rows.map(({ name }) => name)).toEqual([
      "GPT 6.3 Astra",
      "GPT 6.2 Astra",
      "GPT 6.2 Sol",
    ]);
    expect(antigravity?.rows.map(({ name }) => name)).toEqual([
      "Gemini 4 Neon",
      "Gemini 3 Neon",
      "Gemini Carbon",
    ]);
  });

  it("have no limit once every provider allows them all", () => {
    const allowed = read({
      providers_allow: ["claude", "codex"],
      models_allow: ["claude/opus", "codex/*"],
    });
    allowed.allow("claude", "all");
    allowed.allow("antigravity", "all");
    expect(allowed.limits()).toEqual(NO_LIMIT);
  });

  it("are the signed ones, word for word, until something changes and once it is put back", () => {
    for (const limits of [
      { providers_allow: ["codex", "claude"], models_allow: [" opus", "gpt-astra", "codex/gpt-9"] },
      { providers_allow: ["claude", "codex", "antigravity"], models_allow: [] },
      { providers_allow: [], models_allow: ["*", "team/opus"] },
    ]) {
      const allowed = read(limits);
      expect(allowed.limits()).toEqual(limits);
      const allowance = allowed.providers()[0]?.allowance ?? "none";
      allowed.allow("claude", "none");
      expect(allowed.limits()).not.toEqual(limits);
      allowed.allow("claude", allowance);
      expect(allowed.limits()).toEqual(limits);
    }
  });

  it("keep the entries of nobody here until a person takes them out", () => {
    const allowed = read({
      providers_allow: ["claude", "lab"],
      models_allow: ["opus", "gemini-9"],
    });
    expect(allowed.strays()).toEqual([
      { text: "lab", of: "provider", on: true },
      { text: "gemini-9", of: "model", on: true },
    ]);
    allowed.allow("claude", "all");
    allowed.allow("codex", "all");
    allowed.allow("antigravity", "all");
    expect(allowed.limits()).toEqual({
      providers_allow: ["claude", "lab", "codex", "antigravity"],
      models_allow: ["gemini-9", "claude/*", "codex/*", "antigravity/*"],
    });
    for (const stray of allowed.strays()) allowed.toggleStray(stray);
    expect(allowed.strays().map(({ on }) => on)).toEqual([false, false]);
    expect(allowed.limits()).toEqual(NO_LIMIT);
  });

  it("leave what other projects have as it was", () => {
    const corp = { ...CODEX, provider: "corp", provider_name: "Codex (corp)" };
    const older = { ...LATER, id: "claude-opus-4", name: "Opus 4", version: "4" };
    const [theirs] = ACME.models as [Model];
    const cases: [Partial<ModelLimits>, string, Allowance, ProviderModelsView, Model][] = [
      [{ models_allow: ["claude/*", "codex/*", "acme/lab/one"] }, "codex", "none", ACME, theirs],
      [{ models_allow: ["claude/*", "codex/*", "acme/lab/one"] }, "corp", "none", ACME, theirs],
      [{ models_allow: ["claude-opus-4", "codex/*"] }, "codex", "some", CLAUDE, older],
      [{ models_allow: ["claude-opus-4", "codex/*"] }, "corp", "none", CLAUDE, older],
      [{ providers_allow: ["claude", "codex", "acme"] }, "claude", "some", ACME, theirs],
      [{ providers_allow: ["claude", "codex", "acme"] }, "codex", "none", ACME, theirs],
    ];
    for (const [limits, provider, allowance, list, model] of cases) {
      const allowed = read(limits, [CLAUDE, CODEX, corp]);
      allowed.allow(provider, allowance);
      const written = allowed.limits();
      const what = `${JSON.stringify(limits)}, ${provider} ${allowance}: ${JSON.stringify(written)}`;
      expect(allowed.problem(), what).toBeNull();
      expect(runs(written, list, model), what).toBe(true);
    }
    const named = { providers_allow: ["claude", "acme"], models_allow: ["claude/opus"] };
    const allowed = read(named, [CLAUDE, CODEX]);
    allowed.allow("claude", "all");
    expect(runs(allowed.limits(), ACME, theirs), "nothing let it run").toBe(false);
    allowed.allow("claude", "none");
    expect(allowed.problem()).toBe("Allow at least one provider.");
  });

  it("change for the provider a person touched and for no other", () => {
    const lists = [...EVERY, TEAM, LAB];
    const signed: Partial<ModelLimits>[] = [
      {},
      { models_allow: ["*"] },
      { models_allow: ["claude/*"] },
      { models_allow: ["opus", "gpt-astra"] },
      { models_allow: ["claude/opus", "team/sonnet", "agent/*"] },
      { models_allow: ["claude-opus-5-5", "agent/lab/one", "codex/*"] },
      { providers_allow: ["claude", "team", "agent"] },
      { providers_allow: ["codex", "team"], models_allow: ["claude/haiku", "codex/gpt-sol"] },
    ];
    const touched = ["codex", "antigravity", "agent"];
    for (const limits of signed) {
      for (const provider of touched) {
        for (const allowance of ["all", "some", "none"] as const) {
          const allowed = read(limits, lists);
          const before = letsRun(allowed.limits(), lists);
          allowed.allow(provider, allowance);
          if (allowed.problem() !== null) continue;
          const after = letsRun(allowed.limits(), lists);
          const what = `${JSON.stringify(limits)}, ${provider} ${allowance}: ${JSON.stringify(allowed.limits())}`;
          const others = lists.filter((list) => list.provider !== provider);
          for (const other of others) {
            expect(after[other.provider], `${other.provider} in ${what}`).toEqual(
              before[other.provider],
            );
          }
          const list = lists.find((each) => each.provider === provider);
          if (allowance === "all")
            expect(after[provider], what).toHaveLength(1 + (list?.models.length ?? 0));
          if (allowance === "some") {
            const rows = allowed.providers().find((each) => each.provider === provider)?.rows ?? [];
            const on = rows.filter((row) => row.on).map(({ text }) => text);
            const models = (list?.models ?? []).map(({ id }) => id).filter((id) => on.includes(id));
            expect(after[provider], what).toEqual(models);
          }
          if (allowance === "none") expect(after[provider], what).toEqual([]);
        }
      }
    }
  });

  it("are what the screen says, whatever a person chooses", () => {
    const lists = [...EVERY, TEAM, LAB];
    const steps = lists.flatMap(({ provider }) =>
      (["all", "some", "none"] as const).map((allowance) => ({ provider, allowance })),
    );
    for (const limits of [
      {},
      { models_allow: ["codex/*"] },
      { models_allow: ["claude/opus", "team/sonnet", "agent/*"] },
      { providers_allow: ["claude", "agent"] },
      { providers_allow: ["codex", "team"], models_allow: ["claude/haiku", "codex/gpt-sol"] },
    ]) {
      for (const [first, second] of steps.flatMap((one) => steps.map((two) => [one, two]))) {
        const allowed = read(limits, lists);
        for (const step of [first, second]) {
          if (step) allowed.allow(step.provider, step.allowance);
        }
        if (allowed.problem() !== null) continue;
        const written = allowed.limits();
        const runs = letsRun(written, lists);
        for (const { provider, allowance, rows } of allowed.providers()) {
          const models = lists.find((list) => list.provider === provider)?.models ?? [];
          const checked = models.filter(({ id }) => rows.some((row) => row.on && row.text === id));
          const shown = {
            all: ["an unknown default", ...models.map(({ id }) => id)],
            some: checked.map(({ id }) => id),
            none: [],
          }[allowance];
          const what = JSON.stringify({ limits, first, second, written });
          expect(runs[provider], `${provider} in ${what}`).toEqual(shown);
        }
      }
    }
  });

  it("read back as they were written", () => {
    const lists = [...EVERY, LAB];
    const allowed = read({}, lists);
    allowed.allow("claude", "some");
    allowed.toggle("claude", "claude-haiku-5-5");
    allowed.toggle("claude", "claude-haiku-4-5");
    allowed.allow("antigravity", "none");
    allowed.allow("agent", "some");
    const again = read(allowed.limits(), lists);
    expect(said(again)).toEqual(said(allowed));
    expect(said(again)).toEqual({
      claude: "Opus 5.6, Opus 5.5, Sonnet 5.6",
      codex: "all",
      antigravity: "none",
      agent: "lab/one",
    });
  });

  it("of a profile hold what is allowed for the program it runs", () => {
    const lists = [CLAUDE, CODEX, TEAM];
    const allowed = read({ models_allow: ["claude/claude-opus-5-6", "codex/*"] }, lists);
    expect(said(allowed)).toEqual({ claude: "Opus 5.6", codex: "all", team: "Opus 5.6" });
    const [, , team] = allowed.providers();
    expect(team?.rows[0]).toMatchObject({ name: "Opus 5.6", on: true, held: true });
    expect(team?.about).toBe("What Claude Code allows is allowed here too.");
    allowed.toggle("team", "claude-opus-5-6");
    expect(said(allowed).team, "it cannot be taken out here").toBe("Opus 5.6");
    allowed.toggle("team", "claude-sonnet-5-6");
    expect(allowed.limits().models_allow).toEqual([
      "claude/claude-opus-5-6",
      "codex/*",
      "team/claude-sonnet-5-6",
    ]);
    allowed.toggle("claude", "claude-haiku-5-5");
    expect(allowed.limits().models_allow, "the profile needs no entry of its own").toEqual([
      "claude/claude-opus-5-6",
      "codex/*",
      "claude/claude-haiku-5-5",
      "team/claude-sonnet-5-6",
    ]);
    allowed.toggle("claude", "claude-haiku-5-5");
    allowed.toggle("claude", "claude-sonnet-5-6");
    allowed.toggle("claude", "claude-opus-5-6");
    expect(said(allowed)).toEqual({
      claude: "Sonnet 5.6",
      codex: "all",
      team: "Opus 5.6, Sonnet 5.6",
    });
    allowed.allow("claude", "all");
    expect(allowed.providers()[2]).toMatchObject({ allowance: "all", canChoose: false });
    allowed.allow("team", "none");
    expect(allowed.limits()).toEqual({ providers_allow: ["claude", "codex"], models_allow: [] });
  });

  it("of a profile come and go with the program it runs, until a person leaves it out", () => {
    const allowed = read({ models_allow: ["codex/*"] }, [...EVERY, TEAM]);
    const nobody = { claude: "none", codex: "all", antigravity: "none", team: "none" };
    expect(said(allowed)).toEqual(nobody);
    allowed.allow("claude", "all");
    const both = { providers_allow: [], models_allow: ["codex/*", "claude/*"] };
    expect(allowed.limits()).toEqual(both);
    expect(allowed.providers()[3]).toMatchObject({
      allowance: "all",
      canChoose: false,
      about: "What Claude Code allows is allowed here too.",
    });
    allowed.allow("claude", "none");
    expect(said(allowed)).toEqual(nobody);

    allowed.allow("claude", "all");
    allowed.allow("team", "none");
    expect(said(allowed)).toEqual({ ...nobody, claude: "all" });
    const byName = { providers_allow: ["claude", "codex"], models_allow: [] };
    expect(allowed.limits(), "only the names can leave it out").toEqual(byName);
    allowed.allow("team", "all");
    expect(allowed.limits()).toEqual(both);
  });

  it("of a profile hold a family that is allowed for the program it runs", () => {
    const allowed = read({ models_allow: ["claude/opus", "team/sonnet"] }, [CLAUDE, TEAM]);
    const team = () => allowed.providers()[1]?.rows.filter(({ on }) => on) ?? [];
    expect(team().map(({ name, held }) => [name, held])).toEqual([
      ["Every Opus", true],
      ["Opus 5.6", true],
      ["Opus 5.5", true],
      ["Every Sonnet", false],
      ["Sonnet 5.6", true],
    ]);
    allowed.toggle("team", "opus");
    expect(allowed.limits().models_allow).toEqual(["claude/opus", "team/sonnet"]);
    allowed.toggle("team", "sonnet");
    expect(allowed.limits().models_allow).toEqual(["claude/opus"]);
  });

  it("wait for a model before they can be signed", () => {
    const allowed = read({ providers_allow: ["claude"] });
    expect(allowed.problem()).toBeNull();
    allowed.allow("codex", "some");
    expect(allowed.problem()).toBe("Choose a model of Codex, or None.");
    allowed.toggle("codex", "gpt-6.2-sol");
    expect(allowed.problem()).toBeNull();
    allowed.allow("codex", "none");
    allowed.allow("claude", "none");
    expect(allowed.problem(), "an empty list would allow everything").toBe(
      "Allow at least one provider.",
    );
  });

  it("cannot be chosen one by one from a provider that lists none", () => {
    const unlisted = { ...CODEX, models: [], default_model: null, note: "Codex is not signed in." };
    const allowed = read({}, [CLAUDE, unlisted]);
    expect(allowed.providers()[1]).toMatchObject({
      canChoose: false,
      about: "Codex is not signed in.",
    });
    const limited = read({ models_allow: ["codex/gpt-6.3-astra", "codex/gpt-sol"] }, [
      CLAUDE,
      unlisted,
    ]);
    expect(limited.providers()[1]).toMatchObject({
      allowance: "some",
      canChoose: true,
      rows: [
        { text: "gpt-sol", name: "Every GPT Sol", detail: "new versions too", on: true },
        { text: "gpt-6.3-astra", name: "GPT 6.3 Astra", detail: "not in its list", on: true },
      ],
    });
  });

  it("stay as signed while nobody said which providers there are", () => {
    const allowed = new AllowedModels({ providers_allow: ["claude"], models_allow: ["opus"] });
    expect(allowed.shown()).toBe("never");
    expect(allowed.providers()).toEqual([]);
    expect(allowed.strays()).toEqual([]);
    expect(allowed.problem()).toBeNull();
    expect(allowed.limits()).toEqual({ providers_allow: ["claude"], models_allow: ["opus"] });
  });
});
