// The models an organization allows, as its administrator chooses them: all, some or none of each
// provider. The policy holds them in two lists, the providers and the entries of models, which
// `OrgPolicy` of `crates/domain/src/policy.rs` judges every session by.
//
// Three traps shape what is written. An empty list is no limit and not an empty allowance, so a
// choice that leaves nothing cannot be signed. An entry can reach further than the provider a
// person sees it under: `opus` speaks of every provider, `claude/opus` of every profile that runs
// Claude Code. So a change keeps each signed entry word for word while everyone it reaches still
// wants it, and gives an entry of their own to the ones that lose it. And the names of providers
// leave out whoever is not in them, the ones of other projects too. So None is a provider with no
// entry, and the names are written only for a policy that has them, or to leave out a profile
// whose program is allowed.
//
// What a person checks is an exact model, so one that comes out later stays off until somebody
// allows it. An entry for a family lets its new versions run, and only a policy written by hand
// has one: it keeps a row of its own, and its versions cannot be taken out while it is there.
// A model with no version in its ID has the ID of its family, so its row says what the entry does.
//
// Reached by: `crates/domain/src/policy.rs`.

import type { KnownCli, Model, ModelRefresh, ProviderModelsView } from "../../protocol/generated";
import { byFamily, isNewer, knownCli, ruleOf } from "./model";
import { ModelLists } from "./modelPicker";

/** The entry for every model. */
const EVERY_MODEL = "*";

/** What the row of an entry says when the versions that come out later can run too. */
const WITH_NEW_VERSIONS = "new versions too";

export type Allowance = "all" | "some" | "none";

export const ALLOWANCES: Readonly<Record<Allowance, string>> = {
  all: "All",
  some: "Some",
  none: "None",
};

/** The two lists of a policy that say which models can run. An empty one is no limit. */
export interface ModelLimits {
  readonly providers_allow: ReadonlyArray<string>;
  readonly models_allow: ReadonlyArray<string>;
}

export interface ProviderLimit {
  readonly provider: string;
  readonly name: string;
  readonly cli: KnownCli | null;
  readonly allowance: Allowance;
  /** Whether a person can allow some of its models and not others. */
  readonly canChoose: boolean;
  /** Why they cannot, or what holds some of them. */
  readonly about: string | null;
  readonly rows: ReadonlyArray<AllowedRow>;
}

/** A model of the provider, or an entry of the policy that is none of them. */
export interface AllowedRow {
  /** How the policy writes it, without its provider. */
  readonly text: string;
  readonly name: string;
  /** What tells an entry from a model of the list. */
  readonly detail: string | null;
  readonly on: boolean;
  /**
   * Whether another entry allows it, so it cannot be taken out here: the one of its family, or
   * one of the program the profile runs.
   */
  readonly held: boolean;
}

/** An entry that speaks of no provider here. Another project can have the one it means. */
export interface Stray {
  readonly text: string;
  readonly of: "provider" | "model";
  readonly on: boolean;
}

/** What one provider is allowed. `models` are its entries, without the provider. */
interface Limit {
  readonly allowance: Allowance;
  readonly models: ReadonlyArray<string>;
}

export class AllowedModels {
  private readonly lists = new ModelLists();
  /** The providers a person changed, without the ones that are back as they were signed. */
  private readonly chosen = new Map<string, Limit>();
  /** The models last checked for a provider, for who goes to another choice and comes back. */
  private readonly checked = new Map<string, ReadonlyArray<string>>();
  /** The strays a person took out, as `strayKey` writes them. */
  private readonly takenOut = new Set<string>();

  constructor(private signed: ModelLimits) {}

  /** The policy in force is another one: what was chosen over the last one goes. */
  signedRead(signed: ModelLimits): void {
    this.signed = signed;
    this.chosen.clear();
    this.checked.clear();
    this.takenOut.clear();
  }

  /** The page comes on screen. Gives the `provider.models` to send. */
  shown(): ModelRefresh | null {
    return this.lists.opened();
  }

  modelsListed(
    refresh: ModelRefresh,
    lists: ReadonlyArray<ProviderModelsView>,
  ): ModelRefresh | null {
    return this.lists.listed(refresh, lists);
  }

  modelsUnlisted(refresh: ModelRefresh): void {
    this.lists.unanswered(refresh);
  }

  /** Whether nobody has said yet which providers there are. */
  isWaiting(): boolean {
    return this.lists.providers().length === 0 && this.lists.isChecking();
  }

  allow(provider: string, allowance: Allowance): void {
    const list = this.listOf(provider);
    if (!list) return;
    const models = allowance === "some" ? this.toStartFrom(list) : [];
    this.choose(list, { allowance, models });
  }

  toggle(provider: string, text: string): void {
    const list = this.listOf(provider);
    const limit = this.providers().find((each) => each.provider === provider);
    const row = limit?.rows.find((each) => each.text === text);
    if (!list || !row || row.held) return;
    const { models } = this.ownLimitOf(list);
    this.choose(list, {
      allowance: "some",
      models: row.on ? models.filter((each) => each !== text) : [...models, text],
    });
  }

  toggleStray(stray: Stray): void {
    const key = strayKey(stray);
    if (!this.takenOut.delete(key)) this.takenOut.add(key);
  }

  providers(): ReadonlyArray<ProviderLimit> {
    return this.lists.providers().map((list) => {
      const { allowance, models } = this.limitOf(list);
      const host = this.hostOf(list);
      const held = host ? this.limitOf(host) : null;
      const isWhole = held?.allowance === "all";
      const rows = this.rowsOf(list, models, held?.allowance === "some" ? held.models : []);
      const canChoose = !isWhole && rows.length > 0;
      const holds = host !== null && (isWhole || rows.some((row) => row.held));
      return {
        provider: list.provider,
        name: list.provider_name,
        cli: list.cli ?? null,
        allowance,
        canChoose,
        about: holds
          ? `What ${host.provider_name} allows is allowed here too.`
          : canChoose
            ? null
            : (list.note ?? `${list.provider_name} lists no models.`),
        rows,
      };
    });
  }

  strays(): ReadonlyArray<Stray> {
    const lists = this.lists.providers();
    if (lists.length === 0) return [];
    const strays = [
      ...this.signed.providers_allow
        .filter((provider) => !this.listOf(provider))
        .map((text) => ({ text, of: "provider" as const })),
      ...this.signed.models_allow
        .filter((entry) => lists.every((list) => modelOf(entry, list) === null))
        .map((text) => ({ text, of: "model" as const })),
    ];
    return strays.map((stray) => ({ ...stray, on: !this.takenOut.has(strayKey(stray)) }));
  }

  /** Why this cannot be signed yet. */
  problem(): string | null {
    if (!this.isChanged()) return null;
    const limits = this.lists.providers().map((list) => ({ list, ...this.limitOf(list) }));
    const unfinished = limits.find(
      ({ allowance, models }) => allowance === "some" && models.length === 0,
    );
    if (unfinished) return `Choose a model of ${unfinished.list.provider_name}, or None.`;
    const { names, entries } = this.written();
    return names?.length === 0 || entries?.length === 0 ? "Allow at least one provider." : null;
  }

  /** What the policy says. While `problem` has something to say, it is not what a person means. */
  limits(): ModelLimits {
    if (!this.isChanged()) return this.signed;
    const { names, entries } = this.written();
    return { providers_allow: names ?? [], models_allow: entries ?? [] };
  }

  /** The two lists of the policy, each `null` when it sets no limit. */
  private written(): { names: string[] | null; entries: string[] | null } {
    const lists = this.lists.providers();
    const allowances = lists.map((list) => this.limitOf(list).allowance);
    const strays = this.strays().filter(({ on }) => on);
    if (strays.length === 0 && allowances.every((allowance) => allowance === "all")) {
      return { names: null, entries: null };
    }
    const { providers_allow: signedNames, models_allow: signedEntries } = this.signed;
    const byName =
      signedNames.length > 0 ||
      lists.some((list) => {
        const host = this.hostOf(list);
        return host !== null && this.isLeftOut(list) && this.limitOf(host).allowance !== "none";
      });
    const byModel =
      !byName ||
      allowances.includes("some") ||
      strays.some(({ of }) => of === "model" || signedEntries.length > 0);
    return {
      names: byName ? this.namesWritten(strays) : null,
      entries: byModel ? this.entriesWritten(strays) : null,
    };
  }

  private isChanged(): boolean {
    return this.chosen.size > 0 || this.takenOut.size > 0;
  }

  private choose(list: ProviderModelsView, limit: Limit): void {
    if (limit.allowance === "some") this.checked.set(list.provider, limit.models);
    this.chosen.delete(list.provider);
    const unchosen = limit.allowance === "some" ? this.signedLimit(list) : this.limitOf(list);
    if (!sameLimit(limit, unchosen)) this.chosen.set(list.provider, limit);
  }

  /** What is checked for who goes to `some`: what was, or everything that can run now. */
  private toStartFrom(list: ProviderModelsView): ReadonlyArray<string> {
    const checked = this.checked.get(list.provider);
    if (checked && checked.length > 0) return checked;
    const signed = this.signedLimit(list);
    const named = signed.models.filter((model) => model !== EVERY_MODEL);
    if (signed.allowance === "some" || this.limitOf(list).allowance !== "all") return named;
    return [...new Set([...named, ...list.models.map(({ id }) => id)])];
  }

  /** What the entries of `list` allow it. */
  private ownLimitOf(list: ProviderModelsView): Limit {
    return this.chosen.get(list.provider) ?? this.signedLimit(list);
  }

  /** What `list` is allowed, with what a profile gets from the program it runs. */
  private limitOf(list: ProviderModelsView): Limit {
    const own = this.ownLimitOf(list);
    const host = this.hostOf(list);
    if (own.allowance === "all" || host === null || this.isLeftOut(list)) return own;
    const held = this.limitOf(host);
    if (held.allowance === "none") return own;
    return held.allowance === "all"
      ? held
      : { allowance: "some", models: [...new Set([...held.models, ...own.models])] };
  }

  /** Whether `list` can run nothing whatever the entries say, because a person chose None or its
   * name is not among the signed ones. */
  private isLeftOut({ provider }: ProviderModelsView): boolean {
    const chosen = this.chosen.get(provider);
    if (chosen) return chosen.allowance === "none";
    const { providers_allow: names } = this.signed;
    return names.length > 0 && !names.includes(provider);
  }

  /** The program that `list` is a profile of, when it is here: the entries for it reach `list`. */
  private hostOf({ provider, cli }: ProviderModelsView): ProviderModelsView | null {
    return cli == null || cli === provider ? null : this.listOf(cli);
  }

  /** The provider with this very name. A policy knows no other way to write one. */
  private listOf(provider: string): ProviderModelsView | null {
    return this.lists.providers().find((list) => list.provider === provider) ?? null;
  }

  private signedLimit(list: ProviderModelsView): Limit {
    const { providers_allow: providers, models_allow: entries } = this.signed;
    const named = entries.map((entry) => modelOf(entry, list)).filter((model) => model !== null);
    const models = [...new Set(named)];
    if (providers.length > 0 && !providers.includes(list.provider)) {
      return { allowance: "none", models };
    }
    if (entries.length === 0 || models.includes(EVERY_MODEL)) return { allowance: "all", models };
    return { allowance: models.length > 0 ? "some" : "none", models };
  }

  private rowsOf(
    list: ProviderModelsView,
    on: ReadonlyArray<string>,
    held: ReadonlyArray<string>,
  ): ReadonlyArray<AllowedRow> {
    const offered = {
      cli: list.cli ?? null,
      defaultModel: list.default_model ?? null,
      models: list.models,
    };
    const families = new Map<string, AllowedRow>();
    const unlisted: AllowedRow[] = [];
    for (const text of new Set([...this.signedLimit(list).models, ...on])) {
      if (text === EVERY_MODEL || list.models.some(({ id }) => id === text)) continue;
      const row = { text, on: on.includes(text), held: held.includes(text) };
      const rule = ruleOf(text, offered);
      if (rule.kind === "latest") {
        const name = `Every ${rule.family.name}`;
        families.set(rule.family.id, { ...row, name, detail: WITH_NEW_VERSIONS });
      } else {
        const name = rule.kind === "fixed" ? rule.name : text;
        unlisted.push({ ...row, name, detail: "not in its list" });
      }
    }
    const rowOf = (model: Model): AllowedRow => {
      const { id, name, family } = model;
      const isItsFamily = family.id === id;
      const isHeld =
        (!isItsFamily && on.includes(family.id)) || held.some((text) => speaksOf(text, model));
      const detail = isItsFamily && list.cli != null ? WITH_NEW_VERSIONS : null;
      return { text: id, name, detail, on: isHeld || on.includes(id), held: isHeld };
    };
    // The list has the newest version that is allowed before the ones that are not.
    const listed = byFamily(list.models).flatMap((versions) => {
      const whole = families.get(versions[0]?.family.id ?? "");
      const newestFirst = versions.toSorted((a, b) => (isNewer(a, b) ? -1 : 1));
      return [...(whole ? [whole] : []), ...newestFirst.map(rowOf)];
    });
    const nobodys = [...families.values()].filter((row) => !listed.includes(row));
    return [...nobodys, ...listed, ...unlisted];
  }

  private namesWritten(strays: ReadonlyArray<Stray>): string[] {
    const { providers_allow: signed } = this.signed;
    const lists = this.lists.providers();
    const allowed = lists.filter((list) => this.limitOf(list).allowance !== "none");
    const kept = signed.filter(
      (name) =>
        allowed.some(({ provider }) => provider === name) ||
        strays.some(({ of, text }) => of === "provider" && text === name),
    );
    // No name was needed until now, so whoever an entry kept for other projects is for gets one.
    const reached = strays.flatMap(({ of, text }) => {
      if (signed.length > 0 || of === "provider") return [];
      const { provider } = readEntry(text);
      return provider === null ? lists.filter((list) => !this.isLeftOut(list)) : [{ provider }];
    });
    const names = [...allowed, ...reached].map(({ provider }) => provider);
    return [...new Set([...kept, ...names])];
  }

  private entriesWritten(strays: ReadonlyArray<Stray>): string[] {
    const { models_allow: signed } = this.signed;
    const lists = this.lists.providers();
    const kept = signed.flatMap((entry) => {
      const reached = lists.flatMap((list) => {
        const model = modelOf(entry, list);
        return model === null ? [] : [{ list, model }];
      });
      if (reached.length === 0) {
        return strays.some(({ of, text }) => of === "model" && text === entry) ? [entry] : [];
      }
      const still = reached.filter(({ list, model }) => this.wants(list, model));
      return still.length === reached.length
        ? [entry]
        : still.map(({ list, model }) => `${list.provider}/${model}`);
    });
    // No entry limited the providers of other projects until now, so each gets one for all of its.
    const others = strays
      .filter(({ of }) => of === "provider" && signed.length === 0)
      .map(({ text }) => `${text}/${EVERY_MODEL}`);
    const missing = lists.flatMap((list) => {
      const host = this.hostOf(list);
      if (this.isLeftOut(list) || (host && this.limitOf(host).allowance === "all")) return [];
      const { allowance, models } = this.ownLimitOf(list);
      return (allowance === "all" ? [EVERY_MODEL] : models)
        .filter((model) => !kept.some((entry) => modelOf(entry, list) === model))
        .map((model) => `${list.provider}/${model}`);
    });
    return [...new Set([...kept, ...others, ...missing])];
  }

  /** Whether the signed entry for `model` still says what `list` is allowed. */
  private wants(list: ProviderModelsView, model: string): boolean {
    if (!this.chosen.has(list.provider)) return true;
    const { allowance, models } = this.limitOf(list);
    if (allowance === "none") return false;
    return allowance === "all" ? model === EVERY_MODEL : models.includes(model);
  }
}

/** Whether an entry with this text, its provider aside, allows `model`. */
function speaksOf(text: string, { id, family }: Model): boolean {
  return text === id || text === family.id;
}

/** An entry taken apart: before the first slash is always the provider. `null` is every one. */
function readEntry(entry: string): { readonly provider: string | null; readonly model: string } {
  const slash = entry.indexOf("/");
  const model = entry.slice(slash + 1).trim();
  return { provider: slash < 0 ? null : entry.slice(0, slash).trim(), model };
}

/** The part of `entry` that names models of `list`, and `null` when it speaks of none of them. */
function modelOf(entry: string, list: ProviderModelsView): string | null {
  const { provider, model } = readEntry(entry);
  if (provider === null) {
    const isIts = model === EVERY_MODEL || list.models.some((each) => speaksOf(model, each));
    return isIts ? model : null;
  }
  const isProgram = knownCli(provider) === provider;
  return provider === (isProgram ? list.cli : list.provider) ? model : null;
}

function sameLimit(a: Limit, b: Limit): boolean {
  if (a.allowance !== b.allowance) return false;
  const all = new Set([...a.models, ...b.models]);
  return a.allowance !== "some" || (all.size === a.models.length && all.size === b.models.length);
}

function strayKey({ of, text }: Pick<Stray, "of" | "text">): string {
  return `${of} ${text}`;
}
