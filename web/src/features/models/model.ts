// Models as the web reads them: the name and the family an ID says, and what a runner's `model:`
// stands for. `crates/domain/src/model.rs` is the twin that every other program reads.
//
// The daemon sorts the lists and names every model on them. What is read here is the rest: a
// draft of the configuration that no daemon has seen, and an ID that no list has. An ID nobody
// lists is not a mistake, because a provider can take more than it lists.

import type { KnownCli, Model, ModelFamily, ModelRule } from "../../protocol/generated";

/** The effort that chooses a level for each task, which is no level of any model. */
export const ADAPTIVE = "adaptive";

/** The effort an entry of a list asks for when it wants the model's own. */
export const OWN_EFFORT = "default";

/** The levels `ADAPTIVE` chooses among: a model that lacks one cannot follow it. */
const ADAPTIVE_LEVELS = ["low", "medium", "high"];

interface CliProfile {
  readonly name: string;
  readonly binary: string;
  /** What every model ID of it starts with. */
  readonly modelPrefix: string;
  /** Every level it knows, weakest first, whatever the model. */
  readonly efforts: ReadonlyArray<string>;
}

const CLIS: Readonly<Record<KnownCli, CliProfile>> = {
  claude: {
    name: "Claude Code",
    binary: "claude",
    modelPrefix: "claude-",
    efforts: ["low", "medium", "high", "xhigh", "max"],
  },
  codex: {
    name: "Codex",
    binary: "codex",
    modelPrefix: "",
    efforts: ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"],
  },
  antigravity: {
    name: "Antigravity",
    binary: "agy",
    modelPrefix: "",
    efforts: ["low", "medium", "high", "xhigh"],
  },
};

/** The CLI that `name`, a provider or a program, is, when Yunta knows it. */
export function knownCli(name: string): KnownCli | null {
  const known = Object.keys(CLIS) as KnownCli[];
  return known.find((cli) => cli === name || CLIS[cli].binary === name) ?? null;
}

/** The levels `cli` knows, whatever the model. */
export function knownEfforts(cli: KnownCli): ReadonlyArray<string> {
  return CLIS[cli].efforts;
}

/**
 * What people call `provider`, which runs `cli`: `Claude Code` for `claude`,
 * `Claude Code (team)` for a profile of it, and its ID for an agent Yunta knows nothing about.
 */
export function providerName(provider: string, cli: KnownCli | null): string {
  if (cli === null) {
    return provider;
  }
  const { name } = CLIS[cli];
  return knownCli(provider) === cli ? name : `${name} (${provider})`;
}

/** What people call an effort level: `Extra high` for `xhigh`. */
export function effortName(level: string): string {
  return level === "xhigh" ? "Extra high" : capitalWord(level);
}

/** `Opus 5.6 · High`, or the name alone without an effort. */
export function modelWords({
  name,
  effort,
}: {
  readonly name: string;
  readonly effort?: string | null | undefined;
}): string {
  return effort == null ? name : `${name} · ${effortName(effort)}`;
}

/** What a reader who does not see the mark is told: `Opus 5.6, High effort, Claude Code`. */
export function spokenModel(
  { name, effort }: { readonly name: string; readonly effort?: string | null | undefined },
  provider: string,
): string {
  return effort == null
    ? `${name}, ${provider}`
    : `${name}, ${effortName(effort)} effort, ${provider}`;
}

/** Whether `ADAPTIVE` has every level it chooses among in `efforts`. */
export function adapts(efforts: ReadonlyArray<string>): boolean {
  return ADAPTIVE_LEVELS.every((level) => efforts.includes(level));
}

/** Whether a model with `efforts` takes `level`, one of its own or `ADAPTIVE`. */
export function takesLevel(efforts: ReadonlyArray<string>, level: string): boolean {
  return efforts.includes(level) || (level === ADAPTIVE && adapts(efforts));
}

/**
 * The effort a session of `model` runs at when `wanted` is asked for: `wanted` unless the model
 * lacks it, else the model's own level, which is `null` when its CLI does not say it.
 */
export function effortFor(
  { efforts, default_effort }: Model,
  wanted: string | null,
): string | null {
  const keeps = wanted !== null && (!efforts || takesLevel(efforts, wanted));
  return keeps ? wanted : (default_effort ?? null);
}

/** What an entry of a runner's `fallback` says takes over from it. */
export type Fallback =
  /** Another runner, with the model it stands for. */
  { readonly kind: "runner"; readonly name: string } | FallbackModel;

/** One model in the runner's own place: `codex/gpt-6.3-astra:high`. */
export interface FallbackModel {
  readonly kind: "model";
  readonly provider: string;
  /** As the `model:` of a runner: an ID, a family for its newest version, or `auto`. */
  readonly model: string;
  /**
   * `OWN_EFFORT` for the model's own. `null` for the level of the runner it takes over from, when
   * the model has it.
   */
  readonly effort: string | null;
}

/**
 * The entry `text` is, or `null` for a text the configuration does not take. The name of a runner
 * holds no `/`, so a text with one is a model. An ID can have a `:` of its own, so what follows the
 * last one is an effort only when it is a level some CLI knows, `ADAPTIVE` or `OWN_EFFORT`.
 */
export function fallbackOf(text: string): Fallback | null {
  const [, provider, rest = ""] = /^([^/]+)(?:\/(.*))?$/.exec(text.trim()) ?? [];
  if (provider === undefined || !/^[a-z][a-z0-9-]*$/.test(provider)) {
    return null;
  }
  if (!text.includes("/")) {
    return { kind: "runner", name: provider };
  }
  const colon = rest.lastIndexOf(":");
  const level = colon < 0 ? "" : rest.slice(colon + 1).toLowerCase();
  const effort = isALevel(level) ? level : null;
  const model = effort === null ? rest : rest.slice(0, colon);
  const namesNone = model === "" || model.endsWith(":") || model.includes("=");
  return namesNone ? null : { kind: "model", provider, model, effort };
}

/** What `provider` runs when nobody says which model, at its own level. */
export function defaultOf(provider: string): FallbackModel {
  return { kind: "model", provider, model: "auto", effort: OWN_EFFORT };
}

/** The text `fallbackOf` reads as `fallback`. */
export function fallbackText(fallback: Fallback): string {
  if (fallback.kind === "runner") {
    return fallback.name;
  }
  const { provider, model, effort } = fallback;
  return `${provider}/${model}${effort === null ? "" : `:${effort}`}`;
}

function isALevel(level: string): boolean {
  const ofClis = Object.values(CLIS).flatMap(({ efforts }) => efforts);
  return [...ofClis, ADAPTIVE, OWN_EFFORT].includes(level);
}

/** The models one provider offers, as its CLI last listed them. */
export interface Offered {
  readonly cli: KnownCli | null;
  /** The ID a session runs when none is asked for. `null` when the CLI does not say. */
  readonly defaultModel: string | null;
  readonly models: ReadonlyArray<Model>;
}

/** Whether `text`, a runner's `model:`, leaves the model to the provider. */
export function saysDefault(text: string): boolean {
  return text === "" || text.toLowerCase() === "auto";
}

/**
 * What `text`, a runner's `model:`, says for a provider that offers `offered`. A provider that
 * lists nothing is read by the text alone: a family has no version in it.
 */
export function ruleOf(text: string | null, offered: Offered): ModelRule {
  const written = text?.trim() ?? "";
  if (saysDefault(written)) {
    return { kind: "provider_default" };
  }
  const listed = offered.models.find((model) => model.id === written);
  if (listed) {
    return { kind: "fixed", id: listed.id, name: listed.name };
  }
  const family = offered.models.find((model) => model.family.id === written)?.family;
  if (family) {
    return { kind: "latest", family };
  }
  const id = ModelId.read(offered.cli, written);
  if (offered.cli !== null && id.isFamily(written)) {
    return { kind: "latest", family: id.family() };
  }
  return { kind: "fixed", id: written, name: id.name() };
}

/** The `model:` that says `rule`. `null` for the default of the provider. */
export function ruleText(rule: ModelRule): string | null {
  switch (rule.kind) {
    case "provider_default":
      return null;
    case "latest":
      return rule.family.id;
    case "fixed":
      return rule.id;
  }
}

/** `Claude Code default`, `Latest Opus` or `Opus 5.5`. */
export function ruleLabel(rule: ModelRule, provider: string): string {
  switch (rule.kind) {
    case "provider_default":
      return `${provider} default`;
    case "latest":
      return `Latest ${rule.family.name}`;
    case "fixed":
      return rule.name;
  }
}

/** The model `rule` stands for today. `null` when the provider does not list it. */
export function modelToday(rule: ModelRule, { defaultModel, models }: Offered): Model | null {
  if (rule.kind === "latest") {
    return newestOf(rule.family.id, models);
  }
  const id = rule.kind === "fixed" ? rule.id : defaultModel;
  return models.find((model) => model.id === id) ?? null;
}

/** The newest version of the family of a fixed model that is no longer the newest. */
export function newerThan(rule: ModelRule, { models }: Offered): Model | null {
  const fixed = rule.kind === "fixed" ? models.find((model) => model.id === rule.id) : undefined;
  const newest = fixed ? newestOf(fixed.family.id, models) : null;
  return fixed && newest && isNewer(newest, fixed) ? newest : null;
}

/** Whether the version of `model` is over the one of `other`, of the same family. */
export function isNewer(model: Model, other: Model): boolean {
  const theirs = versionOf(other);
  for (const [at, part] of versionOf(model).entries()) {
    const beside = theirs[at];
    if (part !== beside) {
      return beside === undefined || part > beside;
    }
  }
  return false;
}

function versionOf({ version }: Model): ReadonlyArray<number> {
  return version?.split(".").map(Number) ?? [];
}

function newestOf(family: string, models: ReadonlyArray<Model>): Model | null {
  return models.find((model) => model.latest && model.family.id === family) ?? null;
}

/** `models` by family, each family where its first model is. */
export function byFamily(models: ReadonlyArray<Model>): ReadonlyArray<ReadonlyArray<Model>> {
  const families = new Map<string, Model[]>();
  for (const model of models) {
    const versions = families.get(model.family.id);
    if (versions) {
      versions.push(model);
    } else {
      families.set(model.family.id, [model]);
    }
  }
  return [...families.values()];
}

/**
 * What people call the model `id` of a provider of `cli` when nothing lists it: `Opus 5.6` for
 * `claude-opus-5-6`.
 */
export function nameOf(cli: KnownCli | null, id: string): string {
  return ModelId.read(cli, id).name();
}

/** An ID taken apart: `claude-opus-5-6` is the word `opus`, then version 5.6. */
class ModelId {
  private constructor(
    /** The words that name the family, without the prefix every ID of the CLI has. */
    private readonly words: ReadonlyArray<string>,
    private readonly version: ReadonlyArray<number>,
    /** How many of `words` stand before the version. */
    private readonly beforeVersion: number,
    /** What a bracket at the end asks for, as `[1m]` does. */
    private readonly variant: string,
    /** Whether nothing says how the ID is written, so it is its own name. */
    private readonly opaque: boolean,
  ) {}

  static read(cli: KnownCli | null, id: string): ModelId {
    const whole = new ModelId([id], [], 1, "", true);
    if (cli === null) {
      return whole;
    }
    const bracket = id.indexOf("[");
    const end = bracket < 0 ? id.length : bracket;
    const { modelPrefix } = CLIS[cli];
    const written = id.slice(0, end);
    const base = written.startsWith(modelPrefix) ? written.slice(modelPrefix.length) : written;
    const words: string[] = [];
    const version: number[] = [];
    let beforeVersion = 0;
    for (const part of undated(base)) {
      const isVersion = /^\d+(\.\d+)*$/.test(part);
      if (isVersion && (version.length === 0 || beforeVersion === words.length)) {
        beforeVersion = words.length;
        version.push(...part.split(".").map(Number));
      } else {
        words.push(part);
      }
    }
    return words.length === 0
      ? whole
      : new ModelId(words, version, beforeVersion, id.slice(end), false);
  }

  family(): ModelFamily {
    return { id: `${this.words.join("-")}${this.variant}`, name: this.wordsWith("") };
  }

  name(): string {
    return this.wordsWith(this.version.join("."));
  }

  /**
   * Whether `text`, which was read into this, is a family and not one model: it has no version
   * and is written as families are.
   */
  isFamily(text: string): boolean {
    return this.version.length === 0 && /^[a-z0-9-]*$/.test(text);
  }

  /** The words as people read them, with `version` where the ID has it. */
  private wordsWith(version: string): string {
    if (this.opaque) {
      return this.words.join("");
    }
    const words = this.words.map((word) => (word === "gpt" ? "GPT" : capitalWord(word)));
    words.splice(this.beforeVersion, 0, version);
    return [...words, this.variant].filter((word) => word !== "").join(" ");
  }
}

/** The parts of `base` but for the date it came out, `20251001` or `2025-10-01`. */
function undated(base: string): ReadonlyArray<string> {
  const isOf = (digits: number, part = "") => part.length === digits && /^\d+$/.test(part);
  const parts = base.split("-").filter((part) => !isOf(8, part));
  const date = parts.findIndex(
    (year, at) => isOf(4, year) && isOf(2, parts[at + 1]) && isOf(2, parts[at + 2]),
  );
  return date < 0 ? parts : parts.toSpliced(date, 3);
}

function capitalWord([first = "", ...rest]: string): string {
  return first.toUpperCase() + rest.join("");
}
