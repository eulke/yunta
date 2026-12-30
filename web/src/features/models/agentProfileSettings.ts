// The profiles in Settings: what the screen of one configuration layer holds while a person chooses
// each profile's identity, model and fallbacks. No RPC, no clock and no painting.
//
// `crates/render/src/agent_profile_settings.rs` is its twin, and
// `crates/testkit/data/model_picker_script.json` the script that proves both.
//
// A person who configures writes a rule, not a version: what the provider runs by default, the
// newest of a family, or one version that stays. The picker is the one of a run (`./modelPicker`)
// with the rules in one tab and the versions in the other, and every row stands for the
// `ProviderRule` it writes. Provider, model and effort change together, so an agent profile never keeps the
// model of a provider it left.
//
// A screen makes one `AgentProfileSettings` for each layer it edits and calls it in this order:
//
// 1. `formRead` with each `ConfigForm` the daemon gives, and `shown` when the profiles come on
//    screen, which gives the `provider.models` to send. The answers go to `modelsListed` and
//    `modelsUnlisted`, and what `provider.status` said to `providersRead`.
// 2. `profiles` to paint the table, under `lead`.
// 3. `act` for each thing the person does. Its `edits` go to the draft at once, the way the screen
//    applies any other edit, and the form the daemon gives back for that draft goes to `formRead`
//    again. Keep the text draft in the editor and apply both identity fields with `set_identity`.
// 4. `openView` to paint what is open, if anything is: the rule of an agent profile or its fallbacks.
// 5. Before it saves, a `create_agent_profile`, whose edits write the profile being added. `canSave` says
//    whether that profile is complete.
//
// What it changed shows at once, without waiting for the form: a layer overrides a whole profile, so
// the entry of this layer is the one in force, and an agent profile of another layer is written whole here
// the first time it is edited.

import {
  AGENT_PROFILE_ICONS,
  type AgentProfileIcon,
  type ConfigAgentProfileChoice,
  type ConfigEdit,
  type ConfigForm,
  type KnownCli,
  type Model,
  type ModelRule,
  type ProviderModelsView,
  type ProviderStatusView,
  type Refresh,
} from "../../protocol/generated";
import {
  defaultOf,
  effortFor,
  type Fallback,
  type FallbackModel,
  fallbackOf,
  fallbackText,
  knownCli,
  knownEfforts,
  modelToday,
  modelWords,
  newerThan,
  type Offered,
  OWN_EFFORT,
  providerName,
  ruleLabel,
  ruleOf,
  ruleText,
  takesLevel,
} from "./model";
import {
  beside,
  type Dock,
  type EffortView,
  leavingOut,
  levelBeside,
  type ModelChoice,
  ModelLists,
  type ModelRef,
  Offer,
  OpenPicker,
  offeredLevels,
  type PickerAction,
  type Provider,
  type Row,
  type Section,
  STARTS,
  type Way,
  wordsOfStops,
} from "./modelPicker";
import { roleNameProblem } from "./roleName";
import { listed } from "./words";

/** The action that starts an agent profile: an `add_agent_profile`. */
export const ADD_PROFILE = "Add agent profile";
/** The heading over what a run does without the profile. */
export const IF_IT_CANNOT_RUN = "If it can't run";
/** What a run does without an agent profile that has no fallback. */
const STOP_THE_RUN = "Stop the run";
/** What an agent profile this layer does not write reads beside its name. */
export const FROM_OTHER_LAYERS = "Inherited from other layers";
/** What the search of the fixed versions reads while it is empty. */
export const SEARCH_OR_TYPE = "Search or type a model ID";
/** The row of a `FallbackList` that opens its models: an `another_model`. */
export const ANOTHER_MODEL = "Another model";
/** The last line of a `FallbackList`. */
export const FALLBACKS_IN_ORDER = "In order, also when a request is flagged.";
const STOPS_AND_WAITS = "The run stops and waits for you.";
const PICK_ONE = "Pick what this agent profile should use.";
const NOT_REPORTED = "not reported";

/** An agent profile of the table. */
export type AgentProfileRef =
  /** By its name, as the configuration writes it. */
  | { readonly kind: "named"; readonly name: string }
  /** The one being added, which has no entry yet. */
  | { readonly kind: "new" };

export const NEW_PROFILE: AgentProfileRef = { kind: "new" };

export function profileNamed(name: string): AgentProfileRef {
  return { kind: "named", name };
}

export function sameAgentProfile(a: AgentProfileRef, b: AgentProfileRef): boolean {
  return a.kind === "named" ? b.kind === "named" && a.name === b.name : b.kind === "new";
}

/** What an agent profile says of its model, for one provider: what a row of the picker writes. */
export interface ProviderRule {
  readonly provider: string;
  readonly rule: ModelRule;
}

/**
 * The two kinds of rule, each with its list: the ones that move to new versions by themselves, and
 * one version until someone changes it.
 */
export type RuleTab = "latest" | "fixed";

export const RULE_TABS: Readonly<Record<RuleTab, string>> = {
  latest: "Latest version",
  fixed: "Fixed version",
};

/** What a person does with the profiles. */
export type AgentProfilesAction =
  /** Applies the editor's draft. A null icon or blank personality clears that field. */
  | {
      readonly kind: "set_identity";
      readonly profile: AgentProfileRef;
      readonly icon: AgentProfileIcon | null;
      readonly personality: string;
    }
  /** Opens the rule of an agent profile, on the tab in force. */
  | { readonly kind: "open_model"; readonly profile: AgentProfileRef }
  /** Opens what a run does without the profile. */
  | { readonly kind: "open_fallbacks"; readonly profile: string }
  | { readonly kind: "show_tab"; readonly tab: RuleTab }
  /** Takes a step in the open picker. */
  | { readonly kind: "picker"; readonly action: PickerAction<ProviderRule> }
  /** Takes `RulePicker.followLatest`. */
  | { readonly kind: "follow_latest" }
  /** The model or the fallbacks that are open, whichever. */
  | { readonly kind: "close" }
  /** Adds an agent profile to its open list of fallbacks, as the last one. */
  | { readonly kind: "add_fallback"; readonly profile: string }
  /** Opens the models the open list of fallbacks can take, or closes them. */
  | { readonly kind: "another_model" }
  /**
   * Takes a step in those models. A pick adds the model to the list, as the last one, and closes
   * them.
   */
  | { readonly kind: "fallback_models"; readonly action: PickerAction }
  /** The fallback at this place of the list takes the one before. */
  | { readonly kind: "move_fallback_up"; readonly at: number }
  | { readonly kind: "move_fallback_down"; readonly at: number }
  | { readonly kind: "remove_fallback"; readonly at: number }
  /** Takes the profile out of this layer. One another layer defines comes back. */
  | { readonly kind: "remove_agent_profile"; readonly profile: string }
  /** Starts an agent profile. Nothing while there is one without a name or a model. */
  | { readonly kind: "add_agent_profile" }
  /** Makes the name of the profile being added this text. */
  | { readonly kind: "name_agent_profile"; readonly name: string }
  /** Writes the profile being added. Nothing while `canSave` says no. */
  | { readonly kind: "create_agent_profile" }
  | { readonly kind: "cancel_agent_profile" };

/** What a screen does after an action. */
export interface AgentProfilesReaction {
  /** For the draft of the layer, in order. */
  readonly edits: ReadonlyArray<ConfigEdit>;
  /** The `provider.models` to send. */
  readonly ask: Refresh | null;
}

interface AgentProfileIdentity {
  readonly icon: AgentProfileIcon | null;
  readonly personality: string | null;
}

/** One line of the table. */
export interface AgentProfileRow extends AgentProfileIdentity {
  readonly profile: AgentProfileRef;
  /** The text of the field for the one being added. */
  readonly name: string;
  /** `null` for an agent profile nobody chose a model for: `CHOOSE_A_MODEL`. */
  readonly model: RuleWords | null;
  /**
   * `reviewer, GPT 6.3 Astra`, or `STOP_THE_RUN`. `null` for the one being added, whose fallbacks
   * are chosen once it exists.
   */
  readonly fallbacks: string | null;
  /** Another layer writes it: `FROM_OTHER_LAYERS`. There is nothing here to remove. */
  readonly inherited: boolean;
  /** `fixer falls back to it.`, to say before it is removed. */
  readonly namedBy: string | null;
  /** What is wrong with its name or with its fallbacks. */
  readonly problem: string | null;
}

export interface RuleWords {
  /** The CLI that runs it, for its mark. `null` for an agent Yunta knows nothing about. */
  readonly cli: KnownCli | null;
  /** `Claude Code`, for who does not see the mark. */
  readonly provider: string;
  /** `Latest Opus · High`. */
  readonly label: string;
  readonly state: RuleState | null;
}

/** What a rule stands for today. */
export type RuleState =
  /**
   * The part the rule leaves unsaid: `5.6` beside `Latest Opus`, `Opus 5.6` beside `Claude Code
   * default`. `not reported` when nobody says it.
   */
  | { readonly kind: "today"; readonly words: string }
  /** `Opus 5.6 is out`, for a fixed version that is no longer the newest. */
  | { readonly kind: "newer_is_out"; readonly words: string };

/** What is open over the table. */
export type OpenView =
  ({ readonly kind: "rule" } & RulePicker) | ({ readonly kind: "fallbacks" } & FallbackList);

export interface RulePicker {
  readonly profile: AgentProfileRef;
  /** The profile's name, or `Model` for the one being added. */
  readonly title: string;
  readonly tab: RuleTab;
  /** The text of the search, under `SEARCH_OR_TYPE`. `null` on a tab without one. */
  readonly search: string | null;
  readonly sections: ReadonlyArray<Section<ProviderRule>>;
  /** `No model matches “x”.`, in place of the sections. */
  readonly noMatch: string | null;
  readonly dock: Dock;
  /** `Follow the latest Opus`, an action beside what the dock says of an old version. */
  readonly followLatest: string | null;
  /** The keys it writes, in order: `provider: claude model: opus effort: high`. */
  readonly yaml: ReadonlyArray<readonly [key: string, value: string]>;
  /** `Checked 2 min ago`, beside `LOOK_FOR_NEW_MODELS`. */
  readonly checked: string;
  readonly checking: boolean;
}

/** What a run does without an agent profile, in order. */
export interface FallbackList {
  readonly profile: string;
  /** `If builder can't run`. */
  readonly title: string;
  readonly entries: ReadonlyArray<FallbackRow>;
  /** Whether the entries have an order to change. */
  readonly moves: boolean;
  /** What it says in place of the entries when there is none. */
  readonly empty: string | null;
  /** `Then try`, or `Try first`, over `others` and `ANOTHER_MODEL`. */
  readonly add: string;
  /** The profiles that can be added: none is itself or already there. */
  readonly others: ReadonlyArray<FallbackRow>;
  /** The models that can be added, under `ANOTHER_MODEL` while it is open. */
  readonly models: FallbackModels | null;
}

/** One that takes over from an agent profile. */
export interface FallbackRow {
  /** Another profile, whose model stands beside its name, or a model, which is all it shows. */
  readonly kind: "agent_profile" | "model";
  /** An inline model keeps the icon of the profile that lists it. */
  readonly icon: AgentProfileIcon | null;
  /** `reviewer` or `GPT 6.3 Astra`: what the table calls it, and what is done with it. */
  readonly name: string;
  /** `GPT 6.3 Astra · High`. `null` for an agent profile nobody defines. */
  readonly model: RuleWords | null;
  /** Why it takes over from nobody. */
  readonly problem: string | null;
}

/**
 * The models a list can take: every one the pickers have, but the profile's own and the ones it has
 * already.
 */
export interface FallbackModels {
  /** The text of the search, under `SEARCH_MODELS`. */
  readonly search: string;
  readonly sections: ReadonlyArray<Section>;
  /** `No model matches “x”.`, in place of the sections. */
  readonly noMatch: string | null;
}

/** The list of the profile `name`, which `entry` defines, up to one of its entries. */
interface ListSoFar {
  readonly name: string;
  readonly entry: Entry;
  readonly before: ReadonlyArray<Fallback>;
}

/** One profile as a layer writes it. What is not text there reads as absent. */
interface Entry extends AgentProfileIdentity {
  readonly provider: string | null;
  readonly model: string | null;
  readonly effort: string | null;
  readonly fallback: ReadonlyArray<Fallback>;
}

/** Whether a CLI goes on with a model it chooses after a flagged request, as far as anybody knows. */
const CHOOSES_WHEN_FLAGGED: Readonly<Record<KnownCli, boolean>> = {
  claude: true,
  codex: true,
  antigravity: false,
};

const NO_ENTRY: Entry = {
  provider: null,
  model: null,
  effort: null,
  fallback: [],
  icon: null,
  personality: null,
};

const NOTHING: AgentProfilesReaction = { edits: [], ask: null };

/** The profiles of one layer of the configuration. */
export class AgentProfileSettings {
  /** The entries this layer writes. */
  private written = new Map<string, Entry>();
  /**
   * The ones in force that come from other layers, those this layer overrides included when they
   * are known.
   */
  private inherited = new Map<string, Entry>();
  /** The providers of the configuration, which a list may not have yet. */
  private providers = new Map<string, KnownCli | null>();
  private readonly lists = new ModelLists();
  /** Why no session starts on a provider on this machine, in a few words. */
  private stops: ReadonlyMap<string, string> = new Map();
  private open:
    | {
        readonly kind: "rule";
        of: AgentProfileRef;
        tab: RuleTab;
        readonly picker: OpenPicker;
        /** The provider the profile had when it opened. */
        readonly cameWith: string | null;
      }
    | {
        readonly kind: "fallbacks";
        readonly of: string;
        /** The models that can be added, while they are open. */
        models: OpenPicker | null;
      }
    | null = null;
  private adding: { name: string; entry: Entry } | null = null;

  constructor(
    /** The project of the layer. `null` when the screen edits defaults or a private file. */
    private readonly project: string | null,
  ) {}

  /** What the screen says before the table. */
  lead(): string {
    return this.project === null
      ? "Choose a model, identity and fallback for each profile."
      : `Choose the model, identity and fallback for each profile in ${this.project}.`;
  }

  /**
   * The form of the draft, with the catalog the daemon resolved for it. One without a catalog says
   * nothing of other layers.
   */
  formRead({ values, catalog }: Pick<ConfigForm, "values" | "catalog">): void {
    const written = objectAt(objectAt(values)?.agent_profiles) ?? {};
    this.written = new Map(
      Object.entries(written).map(([name, entry]) => [name, entryWritten(entry)]),
    );
    if (catalog) {
      // One this layer overrides is in the catalog as this layer writes it.
      const kept = [...this.inherited].filter(([name]) => this.written.has(name));
      const others = catalog.agent_profiles.filter(({ name }) => !this.written.has(name));
      this.inherited = new Map([
        ...kept,
        ...others.map((profile): [string, Entry] => [profile.name, entryChosen(profile)]),
      ]);
      this.providers = new Map(
        catalog.providers.map(({ id, cli }) => [id, cli == null ? null : knownCli(cli)]),
      );
    }
    const { open } = this;
    if (open && !this.entry(open.kind === "rule" ? open.of : profileNamed(open.of))) {
      this.open = null;
    }
  }

  /** The profiles come on screen. Gives the `provider.models` to send. */
  shown(): Refresh | null {
    return this.lists.opened();
  }

  /** The lists that answer the `provider.models` sent with `refresh`. Gives the next one to send. */
  modelsListed(refresh: Refresh, lists: ReadonlyArray<ProviderModelsView>): Refresh | null {
    return this.lists.listed(refresh, lists);
  }

  /** The `provider.models` sent with `refresh` got an error. The screen keeps what it has. */
  modelsUnlisted(refresh: Refresh): void {
    this.lists.unanswered(refresh);
  }

  /** What `provider.status` says of the providers of this machine. */
  providersRead(providers: ReadonlyArray<ProviderStatusView>): void {
    this.stops = wordsOfStops(providers);
  }

  /** Takes a step. One the screen does not offer now does nothing. */
  act(action: AgentProfilesAction): AgentProfilesReaction {
    switch (action.kind) {
      case "set_identity": {
        const { profile, icon, personality } = action;
        const entry = this.entry(profile);
        if (!entry) {
          return NOTHING;
        }
        const after = { ...entry, icon, personality: personality.trim() || null };
        return { edits: this.write(profile, after), ask: null };
      }
      case "open_model": {
        const entry = this.entry(action.profile);
        if (!entry) {
          return NOTHING;
        }
        const rule = this.ruleOf(entry);
        const tab = rule ? tabOf(rule) : "latest";
        const picker = new OpenPicker(entry.effort);
        this.open = { kind: "rule", of: action.profile, tab, picker, cameWith: entry.provider };
        return { edits: [], ask: this.lists.opened() };
      }
      case "open_fallbacks":
        if (this.named(action.profile)) {
          this.open = { kind: "fallbacks", of: action.profile, models: null };
        }
        return NOTHING;
      case "another_model": {
        const { open } = this;
        if (open?.kind !== "fallbacks") {
          return NOTHING;
        }
        open.models = open.models ? null : new OpenPicker(null);
        return { edits: [], ask: open.models && this.lists.opened() };
      }
      case "close":
        this.open = null;
        return NOTHING;
      case "show_tab":
        if (this.open?.kind === "rule") {
          this.open.tab = action.tab;
          this.open.picker.searched = "";
        }
        return NOTHING;
      case "picker":
        return action.action.kind === "look_for_new"
          ? { edits: [], ask: this.lists.lookForNew() }
          : { edits: this.actInPicker(action.action), ask: null };
      case "follow_latest": {
        const latest = this.latestOfTheOpenRule();
        return { edits: latest ? this.pick(latest) : [], ask: null };
      }
      case "fallback_models":
        return action.action.kind === "look_for_new"
          ? { edits: [], ask: this.lists.lookForNew() }
          : this.actInFallbackModels(action.action);
      case "add_fallback":
        return this.changeFallbacks((list) => [
          ...list,
          { kind: "agent_profile", name: action.profile },
        ]);
      case "move_fallback_up":
        return this.changeFallbacks((list) => swapped(list, action.at - 1));
      case "move_fallback_down":
        return this.changeFallbacks((list) => swapped(list, action.at));
      case "remove_fallback":
        return this.changeFallbacks((list) => list.filter((_, at) => at !== action.at));
      case "remove_agent_profile":
        return { edits: this.remove(action.profile), ask: null };
      case "add_agent_profile":
        this.adding ??= { name: "", entry: NO_ENTRY };
        return NOTHING;
      case "name_agent_profile":
        if (this.adding) {
          this.adding.name = action.name;
        }
        return NOTHING;
      case "create_agent_profile":
        return { edits: this.create(), ask: null };
      case "cancel_agent_profile":
        this.adding = null;
        if (this.open?.kind === "rule" && this.open.of.kind === "new") {
          this.open = null;
        }
        return NOTHING;
    }
  }

  /** Whether the draft can be saved: not while the profile being added lacks a name or a model. */
  canSave(): boolean {
    return this.adding === null || this.nameToCreate() !== null;
  }

  /** The table: the profiles by name, then the one being added. */
  profiles(): ReadonlyArray<AgentProfileRow> {
    const rows = this.inForce().map(([name, entry]): AgentProfileRow => {
      const fallbacks = this.fallbacksOf(name, entry);
      const problems = fallbacks.flatMap(({ problem }) => problem ?? []);
      return {
        profile: profileNamed(name),
        name,
        icon: entry.icon,
        personality: entry.personality,
        model: this.wordsOf(entry),
        fallbacks: fallbacks.map((each) => each.name).join(", ") || STOP_THE_RUN,
        inherited: !this.written.has(name),
        namedBy: this.namedBy(name),
        problem: problems[0] ?? null,
      };
    });
    if (!this.adding) {
      return rows;
    }
    const { name, entry } = this.adding;
    return [
      ...rows,
      {
        profile: NEW_PROFILE,
        name,
        icon: entry.icon,
        personality: entry.personality,
        model: this.wordsOf(entry),
        fallbacks: null,
        inherited: false,
        namedBy: null,
        problem: this.nameProblem(name.trim()),
      },
    ];
  }

  openView(now: number): OpenView | null {
    const { open } = this;
    if (!open) {
      return null;
    }
    if (open.kind === "rule") {
      const entry = this.entry(open.of);
      return entry && { kind: "rule", ...this.rulePicker(entry, open, now) };
    }
    const entry = this.named(open.of);
    if (!entry) {
      return null;
    }
    const entries = this.fallbacksOf(open.of, entry);
    const others = this.inForce().filter(
      ([name]) => name !== open.of && !hasAgentProfile(entry.fallback, name),
    );
    return {
      kind: "fallbacks",
      profile: open.of,
      title: `If ${open.of} can't run`,
      entries,
      moves: entries.length > 1,
      empty: entries.length === 0 ? this.withNobody(entry) : null,
      add: entries.length === 0 ? "Try first" : "Then try",
      others: others.map(([name, other]) => ({
        kind: "agent_profile",
        name,
        icon: other.icon,
        model: this.wordsOf(other),
        problem: null,
      })),
      models: open.models && this.modelsToAdd(entry, open.models, now),
    };
  }

  /** What a run does when nobody takes over from `entry`, as far as it is known. */
  private withNobody(entry: Entry): string {
    const cli = entry.provider === null ? null : this.cliOf(entry.provider);
    return cli === null || !CHOOSES_WHEN_FLAGGED[cli]
      ? STOPS_AND_WAITS
      : `${STOPS_AND_WAITS} On a flagged request, ${providerName(cli, cli)} goes on with a model it chooses.`;
  }

  private modelsToAdd(entry: Entry, picker: OpenPicker, now: number): FallbackModels {
    const sections = picker.sections(this.offerToAdd(entry, now));
    return { search: picker.searched, sections, noMatch: picker.noMatch(sections) };
  }

  /**
   * The models the list of `entry` can take: without its own, the ones it has, and what an agent profile
   * in it starts with already.
   */
  private offerToAdd(entry: Entry, now: number): Offer {
    const starts = this.listOf(entry).map((each) => {
      if (each.kind === "model") {
        return this.choiceInPlaceOf(entry, each);
      }
      const profile = this.named(each.name);
      const choice = profile && this.choiceOf(profile);
      const { provider, id } = choice?.model ?? {};
      if (provider === undefined || id == null) {
        return null;
      }
      const added = { kind: "model", provider, model: id, effort: null } as const;
      return sameValue(this.choiceInPlaceOf(entry, added), choice) ? choice : null;
    });
    const taken = [this.choiceOf(entry), ...starts].filter((choice) => choice !== null);
    return new Offer({
      lists: this.lists,
      providers: this.knownProviders(),
      without: taken.map(({ model }) => model),
      now,
    });
  }

  private actInFallbackModels(action: PickerAction): AgentProfilesReaction {
    const { open } = this;
    const entry = open?.kind === "fallbacks" ? this.named(open.of) : null;
    if (open?.kind !== "fallbacks" || !open.models || !entry) {
      return NOTHING;
    }
    const { models: picker } = open;
    const offer = this.offerToAdd(entry, 0);
    let picked: ModelRef | null = null;
    switch (action.kind) {
      case "search":
        picker.searched = action.text;
        break;
      case "fold_older":
        picker.foldOlder(action.provider);
        break;
      case "pick":
        picked = offer.has(action.picks) ? action.picks : null;
        break;
      case "take_first_match":
        picked = picker.firstMatch(picker.sections(offer));
        break;
      // No model is picked while a list is open, so there is none to step from and no level.
      default:
        break;
    }
    const forbids = picked && offer.forbids(picked, this.cliOf(picked.provider));
    if (picked === null || picked.id === null || forbids !== null) {
      return NOTHING;
    }
    open.models = null;
    const provider = this.lists.toWrite(picked.provider);
    const model: Fallback = { kind: "model", provider, model: picked.id, effort: null };
    return this.changeFallbacks((list) => [...list, model]);
  }

  private rulePicker(
    entry: Entry,
    { of, tab, picker }: { of: AgentProfileRef; tab: RuleTab; picker: OpenPicker },
    now: number,
  ): RulePicker {
    const inForce = this.ruleOf(entry);
    const sections = this.rows(tab, picker, inForce, now).map((found) => found.section);
    const { checked, checking } = this.lists.footer("", now);
    const newer = inForce && tabOf(inForce) === tab ? this.newerThan(inForce) : null;
    const about = inForce ? this.about(inForce, tab) : PICK_ONE;
    return {
      profile: of,
      title: of.kind === "named" ? of.name : "Model",
      tab,
      search: tab === "fixed" ? picker.searched : null,
      sections,
      noMatch: picker.noMatch(sections),
      dock: { about: { kind: "words", text: about }, effort: this.effort(entry, picker) },
      followLatest: newer && `Follow the latest ${newer.family.name}`,
      yaml: yamlOf(entry, inForce),
      checked,
      checking,
    };
  }

  /** What the rule in force does, for the tab on screen. */
  private about(of: ProviderRule, tab: RuleTab): string {
    const provider = this.nameOf(of.provider);
    const { rule } = of;
    const name = ruleLabel(rule, provider);
    if (this.hasOneVersion(of)) {
      return `${name} comes in one version.`;
    }
    if (tabOf(of) !== tab) {
      switch (rule.kind) {
        case "provider_default":
          return `Now ${provider} decides. Pick a version to stay on it.`;
        case "latest":
          return `Now it follows the latest ${rule.family.name}. Pick a version to stay on it.`;
        case "fixed":
          return `Now it stays on ${name}. Pick one here to get its new versions.`;
      }
    }
    if (!this.today(of) && !this.isAwaited(of)) {
      return rule.kind === "provider_default"
        ? `${provider} decides the model and doesn't say which.`
        : `${provider} doesn't list this ID. Yunta passes it as you wrote it.`;
    }
    const isLimited = this.isLimited(of);
    switch (rule.kind) {
      case "provider_default":
        return isLimited
          ? `${provider} decides the model, among the ones your organization allows.`
          : `${provider} decides the model.`;
      case "latest":
        return isLimited
          ? `Moves to each new ${rule.family.name} your organization allows.`
          : `Moves to each new ${rule.family.name} by itself.`;
      case "fixed":
        return `Stays on ${name} until you change it.`;
    }
  }

  private rows(
    tab: RuleTab,
    picker: OpenPicker,
    inForce: ProviderRule | null,
    now: number,
  ): ReadonlyArray<Found> {
    const isFixed = inForce !== null && tabOf(inForce) === "fixed";
    const offer = new Offer({
      lists: this.lists,
      providers: this.knownProviders(),
      picked: isFixed ? this.choice(inForce, null) : null,
      now,
    });
    const found = offer.providers().map((provider): Found | null => {
      if (tab === "fixed") {
        return this.fixedRows(picker, offer, provider);
      }
      const { id, name, cli } = provider;
      const listed = this.latestRows(id, inForce);
      const rows = listed.filter(({ forbidden, picked }) => forbidden === null || picked);
      const status = offer.status(provider);
      const section = { provider: id, name, cli, status, rows, older: null, refused: null };
      return { section: leavingOut(section, listed.length - rows.length), typed: false };
    });
    return found.filter((each) => each !== null);
  }

  /**
   * The default of `provider`, then the newest of each family. The rule in force keeps its row when
   * no list has it.
   */
  private latestRows(
    provider: string,
    inForce: ProviderRule | null,
  ): ReadonlyArray<Row<ProviderRule>> {
    const offered = this.offered(provider);
    const row = (label: string, rule: ModelRule): Row<ProviderRule> => {
      const picks = { provider, rule };
      const picked = inForce !== null && sameRule(inForce, picks);
      const tag = this.wordsOfToday(picks);
      return { picks, label, tag, picked, forbidden: this.forbids(picks) };
    };
    // An agent Yunta knows nothing about says no families, so each of its models would be one.
    const newest = offered.cli === null ? [] : offered.models.filter((model) => model.latest);
    const rows = [
      row("Default", { kind: "provider_default" }),
      ...newest.map(({ family }) => row(family.name, ruleOf(family.id, offered))),
    ];
    const rule = inForce?.provider === provider ? inForce.rule : null;
    if (rule?.kind === "latest" && !rows.some((each) => each.picked)) {
      rows.push({ ...row(rule.family.name, rule), tag: null });
    }
    return rows;
  }

  /** The versions of `provider`, or the text of the search as an ID where it finds none. */
  private fixedRows(picker: OpenPicker, offer: Offer, provider: Provider): Found | null {
    const { id, name, cli } = provider;
    const section = picker.section(offer, provider);
    if (section) {
      // What the provider runs by default is a rule of the other tab.
      const rows = section.rows.flatMap(ruleRow);
      if (picker.needle() === null || rows.length > 0) {
        const older = section.older && {
          ...section.older,
          rows: section.older.rows.flatMap(ruleRow),
        };
        return { section: { ...section, rows, older }, typed: false };
      }
    }
    const text = picker.searched.trim();
    // One with no version in it reads as a family, which is a rule all the same.
    const rule = ruleOf(text, this.offered(id));
    if (rule.kind === "provider_default") {
      return null;
    }
    const row: Row<ProviderRule> = {
      picks: { provider: id, rule },
      label: `Use “${text}”`,
      tag: null,
      picked: false,
      forbidden: null,
    };
    const status = offer.status(provider);
    const rows = [row];
    return {
      section: { provider: id, name, cli, status, rows, older: null, refused: null },
      typed: true,
    };
  }

  private actInPicker(action: PickerAction<ProviderRule>): ReadonlyArray<ConfigEdit> {
    const { open } = this;
    if (open?.kind !== "rule") {
      return [];
    }
    const { of, tab, picker } = open;
    const entry = this.entry(of);
    if (!entry) {
      return [];
    }
    const inForce = this.ruleOf(entry);
    // What a step lands on does not depend on how long ago a list came.
    const rows = () => this.rows(tab, picker, inForce, 0);
    const step = (way: Way) =>
      beside(
        rows().map((found) => found.section),
        way,
      );
    const moveEffort = (way: Way) => {
      const level = this.levelBeside(entry, way);
      return level === null ? [] : this.takeEffort(level);
    };
    const pick = (rule: ProviderRule | null) =>
      rule && this.forbids(rule) === null ? this.pick(rule) : [];
    switch (action.kind) {
      case "search":
        picker.searched = action.text;
        return [];
      case "fold_older":
        picker.foldOlder(action.provider);
        return [];
      case "pick":
        return pick(action.picks);
      case "pick_next":
        return pick(step("next"));
      case "pick_previous":
        return pick(step("previous"));
      case "take_first_match":
        return pick(firstMatch(picker, rows(), inForce?.provider ?? null));
      case "take_effort":
        return this.takeEffort(action.level);
      case "take_own_effort":
        return this.takeEffort(null);
      case "raise_effort":
        return moveEffort("next");
      case "lower_effort":
        return moveEffort("previous");
      case "look_for_new":
        return [];
    }
  }

  /**
   * Makes `rule` the one of the open profile, at the effort the person wants when its model has it.
   * An agent profile that stays on its provider, or goes back to it, keeps the name it has there. The tab
   * follows the rule, except to one that is on both.
   */
  private pick(rule: ProviderRule): ReadonlyArray<ConfigEdit> {
    const { open } = this;
    const before = open?.kind === "rule" ? this.entry(open.of) : null;
    if (open?.kind !== "rule" || !before) {
      return [];
    }
    const had = [before.provider, open.cameWith].find(
      (name) => name !== null && this.lists.listedAs(name) === rule.provider,
    );
    const { effort, note } = this.effortAt(rule, open.picker.wanted, had !== undefined);
    open.picker.note = note;
    if (!this.hasOneVersion(rule)) {
      open.tab = tabOf(rule);
    }
    return this.write(open.of, {
      ...before,
      provider: had ?? this.lists.toWrite(rule.provider),
      model: ruleText(rule.rule),
      effort,
    });
  }

  /**
   * The effort `rule` is written with when `wanted` is asked for, and what to say when its model
   * does not have it. A rule nobody knows the version of keeps the level when the profile `had` that
   * provider, except the default of one, whose levels nobody can tell.
   */
  private effortAt(
    { provider, rule }: ProviderRule,
    wanted: string | null,
    had: boolean,
  ): { effort: string | null; note: string | null } {
    const fit = this.lists.fit(this.choice({ provider, rule }, null).model, wanted);
    if (fit) {
      return { effort: fit.choice.effort === wanted ? wanted : null, note: fit.note };
    }
    const keeps = had && rule.kind !== "provider_default";
    return { effort: keeps ? wanted : null, note: null };
  }

  /** Writes `effort` for the open profile, or leaves it to the model. */
  private takeEffort(effort: string | null): ReadonlyArray<ConfigEdit> {
    const { open } = this;
    const entry = open?.kind === "rule" ? this.entry(open.of) : null;
    if (open?.kind !== "rule" || !entry) {
      return [];
    }
    if (effort !== null) {
      const rule = this.ruleOf(entry);
      const levels = rule && this.lists.levels(this.choice(rule, null).model);
      if (!levels || !offeredLevels(levels, "rule").includes(effort)) {
        return [];
      }
    }
    open.picker.wanted = effort;
    open.picker.note = null;
    return this.write(open.of, { ...entry, effort });
  }

  /** The level a step from the one in force lands on. `null` at the ends. */
  private levelBeside(entry: Entry, way: Way): string | null {
    const rule = this.ruleOf(entry);
    const choice = rule && this.choice(rule, entry.effort);
    const levels = choice && this.lists.levels(choice.model);
    if (!levels) {
      return null;
    }
    const level = levelBeside(levels, "rule", choice.effort, way);
    return level === choice.effort ? null : level;
  }

  private changeFallbacks(
    change: (list: ReadonlyArray<Fallback>) => ReadonlyArray<Fallback>,
  ): AgentProfilesReaction {
    const name = this.open?.kind === "fallbacks" ? this.open.of : null;
    const entry = name === null ? null : this.named(name);
    if (name === null || !entry) {
      return NOTHING;
    }
    const after = { ...entry, fallback: change(entry.fallback) };
    return { edits: this.write(profileNamed(name), after), ask: null };
  }

  /** Makes `after` the entry of `of`. Gives the edits that write it in this layer. */
  private write(of: AgentProfileRef, after: Entry): ReadonlyArray<ConfigEdit> {
    if (of.kind === "new") {
      if (this.adding) {
        this.adding.entry = after;
      }
      return [];
    }
    const { name } = of;
    const before = this.named(name);
    if (before && sameValue(keysOf(before), keysOf(after))) {
      return [];
    }
    const written = this.written.get(name);
    this.written.set(name, after);
    return written
      ? editsTo(written, after, name)
      : [{ op: "set", path: ["agent_profiles", name], value: keysOf(after) }];
  }

  private remove(name: string): ReadonlyArray<ConfigEdit> {
    if (!this.written.delete(name)) {
      return [];
    }
    const { open } = this;
    if (
      open &&
      sameAgentProfile(open.kind === "rule" ? open.of : profileNamed(open.of), profileNamed(name))
    ) {
      this.open = null;
    }
    return [{ op: "unset", path: ["agent_profiles", name] }];
  }

  private create(): ReadonlyArray<ConfigEdit> {
    const name = this.nameToCreate();
    const { adding } = this;
    if (name === null || !adding) {
      return [];
    }
    this.adding = null;
    if (this.open?.kind === "rule" && this.open.of.kind === "new") {
      this.open.of = profileNamed(name);
    }
    return this.write(profileNamed(name), adding.entry);
  }

  /** The name of the profile being added, when it has a good one and a model. */
  private nameToCreate(): string | null {
    const name = this.adding?.name.trim() ?? "";
    const complete = name !== "" && this.adding?.entry.provider != null;
    return complete && this.nameProblem(name) === null ? name : null;
  }

  private nameProblem(name: string): string | null {
    return (
      roleNameProblem(name) ??
      (this.named(name) ? `There is already an agent profile called ${name}.` : null)
    );
  }

  /** Every profile in force, by name. */
  private inForce(): ReadonlyArray<[string, Entry]> {
    const entries = new Map([...this.inherited, ...this.written]);
    return [...entries].toSorted(([a], [b]) => (a < b ? -1 : 1));
  }

  private named(name: string): Entry | null {
    return this.written.get(name) ?? this.inherited.get(name) ?? null;
  }

  private entry(of: AgentProfileRef): Entry | null {
    return of.kind === "named" ? this.named(of.name) : (this.adding?.entry ?? null);
  }

  private namedBy(name: string): string | null {
    const names = this.inForce()
      .filter(([other, entry]) => other !== name && hasAgentProfile(entry.fallback, name))
      .map(([other]) => other);
    const verb = names.length === 1 ? "falls" : "fall";
    return names.length > 0 ? `${listed(names)} ${verb} back to it.` : null;
  }

  /**
   * What each entry in the list of `entry` stands for. The name of a provider that no profile has is
   * the model that provider runs by default.
   */
  private listOf({ fallback }: Entry): ReadonlyArray<Fallback> {
    const isProvider = (name: string) => !this.named(name) && this.isProvider(name);
    return fallback.map((each) =>
      each.kind === "agent_profile" && isProvider(each.name) ? defaultOf(each.name) : each,
    );
  }

  private fallbacksOf(name: string, entry: Entry): ReadonlyArray<FallbackRow> {
    const list = this.listOf(entry);
    return list.map((next, at) => {
      const soFar: ListSoFar = { name, entry, before: list.slice(0, at) };
      return next.kind === "agent_profile"
        ? this.profileRow(soFar, next.name)
        : this.modelRow(soFar, next);
    });
  }

  private profileRow(list: ListSoFar, next: string): FallbackRow {
    const { name, before } = list;
    const found = this.named(next);
    const rule = found && this.ruleOf(found);
    let problem: string | null = null;
    if (next === name) {
      problem = `${name} can't take over from itself.`;
    } else if (!found) {
      problem = `There is no agent profile called ${next}.`;
    } else if (hasAgentProfile(before, next)) {
      problem = `${next} is in the list twice.`;
    } else if (rule) {
      problem = this.startsAgain(list, rule, found.effort);
    }
    return {
      kind: "agent_profile",
      name: next,
      icon: found?.icon ?? null,
      model: found && this.wordsOf(found),
      problem,
    };
  }

  private modelRow(list: ListSoFar, next: FallbackModel): FallbackRow {
    const { rule, effort } = this.inPlaceOf(list.entry, next);
    const label = ruleLabel(rule.rule, this.nameOf(rule.provider));
    let problem: string | null;
    if (!this.isProvider(rule.provider)) {
      problem = `There is no provider called ${rule.provider}.`;
    } else if (this.forbids(rule) !== null) {
      problem = `Your organization doesn't allow ${label}.`;
    } else {
      problem = this.startsAgain(list, rule, effort);
    }
    return {
      kind: "model",
      name: label,
      icon: list.entry.icon,
      model: this.words(rule, effort),
      problem,
    };
  }

  /**
   * Why what runs `rule` at `effort` takes over from nobody after a list: its profile or one before
   * it starts with the same, and what refused that one refuses this one too.
   */
  private startsAgain(
    { name, entry, before }: ListSoFar,
    rule: ProviderRule,
    effort: string | null,
  ): string | null {
    const label = ruleLabel(rule.rule, this.nameOf(rule.provider));
    const startsWith = this.choice(rule, effort);
    const isIt = (other: ModelChoice | null) => sameValue(other, startsWith);
    if (isIt(this.choiceOf(entry))) {
      return `${name} already runs ${label}.`;
    }
    const starts = (each: Fallback) => {
      if (each.kind === "model") {
        return this.choiceInPlaceOf(entry, each);
      }
      const profile = this.named(each.name);
      return profile && this.choiceOf(profile);
    };
    return before.some((each) => isIt(starts(each))) ? `${label} is in the list twice.` : null;
  }

  /**
   * What `model` runs in the place of `entry`, whose list has it: its rule, and the level it writes
   * or else the one of `entry` when its CLI knows it.
   */
  private inPlaceOf(
    entry: Entry,
    model: FallbackModel,
  ): { rule: ProviderRule; effort: string | null } {
    const rule = this.rule(model.provider, model.model);
    if (model.effort !== null) {
      return { rule, effort: model.effort === OWN_EFFORT ? null : model.effort };
    }
    const cli = this.cliOf(rule.provider);
    const { effort } = entry;
    const isKnown = effort !== null && (cli === null || takesLevel(knownEfforts(cli), effort));
    return { rule, effort: isKnown ? effort : null };
  }

  /** What a session starts with when `model` takes the place of `entry`. */
  private choiceInPlaceOf(entry: Entry, model: FallbackModel): ModelChoice {
    const { rule, effort } = this.inPlaceOf(entry, model);
    return this.choice(rule, effort);
  }

  /** What a session of `entry` starts with. `null` for one without a provider. */
  private choiceOf(entry: Entry): ModelChoice | null {
    const rule = this.ruleOf(entry);
    return rule && this.choice(rule, entry.effort);
  }

  /** Whether `name` is a provider. A CLI Yunta knows is one, whether or not its list came. */
  private isProvider(name: string): boolean {
    const listed = this.lists.listedAs(name);
    return (
      knownCli(name) !== null || this.knownProviders().some((provider) => provider.id === listed)
    );
  }

  /** The providers of the form and of its profiles, each once by the name of its list. */
  private knownProviders(): ReadonlyArray<Provider> {
    const ofAgentProfiles = [...this.written.values(), ...this.inherited.values()].flatMap(
      ({ provider }) => (provider === null ? [] : [[provider, knownCli(provider)] as const]),
    );
    const known = new Map<string, KnownCli | null>();
    for (const [provider, cli] of [...this.providers, ...ofAgentProfiles]) {
      const id = this.lists.listedAs(provider);
      if (!known.has(id)) {
        known.set(id, cli);
      }
    }
    return [...known]
      .toSorted(([a], [b]) => (a < b ? -1 : 1))
      .map(([id, cli]) => {
        const why = this.stops.get(id);
        return {
          id,
          name: providerName(id, cli),
          cli,
          starts: why === undefined ? STARTS : { kind: "not_here", why },
          outOfQuotaAt: null,
        };
      });
  }

  private nameOf(provider: string): string {
    const list = this.lists.of(provider);
    return list?.provider_name ?? providerName(provider, this.cliOf(provider));
  }

  private cliOf(provider: string): KnownCli | null {
    const list = this.lists.of(provider);
    if (list) {
      return list.cli ?? null;
    }
    const configured = this.providers.get(provider);
    return configured === undefined ? knownCli(provider) : configured;
  }

  /** What `provider` offers, to read a rule against. */
  private offered(provider: string): Offered {
    const list = this.lists.of(provider);
    return {
      cli: this.cliOf(provider),
      defaultModel: list?.default_model ?? null,
      models: list?.models ?? [],
    };
  }

  /** The rule an entry has, of its provider by the name of its list. */
  private ruleOf({ provider, model }: Entry): ProviderRule | null {
    return provider === null ? null : this.rule(provider, model);
  }

  /** The rule `model` says for the provider `written`, which goes by the name of its list. */
  private rule(written: string, model: string | null): ProviderRule {
    const provider = this.lists.listedAs(written);
    return { provider, rule: ruleOf(model, this.offered(provider)) };
  }

  /** The model a rule stands for today, when its provider lists it. */
  private today({ provider, rule }: ProviderRule): Model | null {
    return modelToday(rule, this.offered(provider));
  }

  private newerThan({ provider, rule }: ProviderRule): Model | null {
    return newerThan(rule, this.offered(provider));
  }

  /** The rule that follows the family of the open profile's, a fixed version with a newer one out. */
  private latestOfTheOpenRule(): ProviderRule | null {
    const entry = this.open?.kind === "rule" ? this.entry(this.open.of) : null;
    const rule = entry && this.ruleOf(entry);
    const newer = rule && this.newerThan(rule);
    return newer && { provider: rule.provider, rule: { kind: "latest", family: newer.family } };
  }

  /**
   * Whether a rule names a model whose name has no version, which is the newest of its family and a
   * fixed one at once.
   */
  private hasOneVersion(rule: ProviderRule): boolean {
    const model = rule.rule.kind === "fixed" ? this.today(rule) : null;
    const isOne = model?.latest === true && model.version == null;
    return isOne && this.cliOf(rule.provider) !== null;
  }

  /** Whether the organization keeps a rule from some version it would move to. */
  private isLimited(rule: ProviderRule): boolean {
    const { provider } = rule;
    const family = this.today(rule)?.family.id;
    return this.offered(provider).models.some(
      (model) => model.family.id === family && this.lists.refuses({ provider, id: model.id }),
    );
  }

  /** Whether what the provider of a rule lists is still on its way. */
  private isAwaited({ provider }: ProviderRule): boolean {
    return this.lists.isChecking() && !this.lists.of(provider)?.models.length;
  }

  /**
   * The model a rule stands for, at the level that a session of it runs at when `effort` is asked
   * for.
   */
  private choice(of: ProviderRule, effort: string | null): ModelChoice {
    const { provider, rule } = of;
    const today = this.today(of);
    return {
      model: { provider, id: rule.kind === "fixed" ? rule.id : (today?.id ?? null) },
      cli: this.cliOf(provider),
      name: today?.name ?? ruleLabel(rule, this.nameOf(provider)),
      effort: today ? effortFor(today, effort) : effort,
    };
  }

  private effort(entry: Entry, picker: OpenPicker): EffortView {
    const rule = this.ruleOf(entry);
    if (!rule) {
      return { kind: "unsaid" };
    }
    const of = entry.effort === null ? "rule_that_writes_none" : "rule";
    return picker.effort(this.lists, this.choice(rule, entry.effort), of);
  }

  /** Why the organization stops a rule today. */
  private forbids(rule: ProviderRule): string | null {
    const { model, cli } = this.choice(rule, null);
    return new Offer({ lists: this.lists, now: 0 }).forbids(model, cli);
  }

  /**
   * The version a rule stands for, as the `today` of a `RuleState` says it. `null` for one version
   * that stays, for a model whose name has no version, and while the lists are on their way.
   */
  private wordsOfToday(rule: ProviderRule): string | null {
    if (rule.rule.kind === "fixed") {
      return null;
    }
    const today = this.today(rule);
    if (today) {
      return rule.rule.kind === "latest" ? (today.version ?? null) : today.name;
    }
    return this.isAwaited(rule) ? null : NOT_REPORTED;
  }

  private wordsOf(entry: Entry): RuleWords | null {
    const rule = this.ruleOf(entry);
    return rule && this.words(rule, entry.effort);
  }

  /** `rule` in words, at the level it runs at when `asked` is asked for. */
  private words(rule: ProviderRule, asked: string | null): RuleWords {
    const provider = this.nameOf(rule.provider);
    const { effort } = this.choice(rule, asked);
    const newer = this.newerThan(rule);
    const today = this.wordsOfToday(rule);
    return {
      cli: this.cliOf(rule.provider),
      provider,
      label: modelWords({ name: ruleLabel(rule.rule, provider), effort }),
      state: newer
        ? { kind: "newer_is_out", words: `${newer.name} is out` }
        : today === null
          ? null
          : { kind: "today", words: today },
    };
  }
}

/** One provider of a tab. */
interface Found {
  readonly section: Section<ProviderRule>;
  /** Its row is the text of the search, which no model matches. */
  readonly typed: boolean;
}

/**
 * What Enter in the search takes: the first model it finds, else the text as an ID, for `provider`
 * when it takes one.
 */
function firstMatch(
  picker: OpenPicker,
  found: ReadonlyArray<Found>,
  provider: string | null,
): ProviderRule | null {
  const sections = (typed: boolean) =>
    found.filter((each) => each.typed === typed).map(({ section }) => section);
  const typed = sections(true);
  const own = typed.filter((section) => section.provider === provider);
  return picker.firstMatch(sections(false)) ?? picker.firstMatch([...own, ...typed]);
}

/** The row of a version as the rule that stays on it. None for the default of the provider. */
function ruleRow({ picks, ...row }: Row): ReadonlyArray<Row<ProviderRule>> {
  const { provider, id } = picks;
  const rule: ModelRule | null = id === null ? null : { kind: "fixed", id, name: row.label };
  return rule ? [{ ...row, picks: { provider, rule } }] : [];
}

function tabOf({ rule }: ProviderRule): RuleTab {
  return rule.kind === "fixed" ? "fixed" : "latest";
}

function sameRule(a: ProviderRule, b: ProviderRule): boolean {
  return (
    a.provider === b.provider &&
    a.rule.kind === b.rule.kind &&
    ruleText(a.rule) === ruleText(b.rule)
  );
}

function objectAt(value: unknown): Record<string, unknown> | null {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : null;
}

function entryWritten(value: unknown): Entry {
  const entry = objectAt(value) ?? {};
  const text = (key: string) => {
    const held = entry[key];
    return typeof held === "string" ? held.trim() || null : null;
  };
  const fallback = Array.isArray(entry.fallback) ? entry.fallback : [];
  return {
    provider: text("provider"),
    model: text("model"),
    effort: text("effort"),
    fallback: entriesIn(fallback.filter((each) => typeof each === "string")),
    icon: AGENT_PROFILE_ICONS.find((icon) => icon === entry.icon) ?? null,
    personality: text("personality"),
  };
}

/** The list `texts` write, without what the configuration does not take. */
function entriesIn(texts: ReadonlyArray<string>): ReadonlyArray<Fallback> {
  return texts.flatMap((text) => fallbackOf(text) ?? []);
}

function hasAgentProfile(list: ReadonlyArray<Fallback>, name: string): boolean {
  return list.some((each) => each.kind === "agent_profile" && each.name === name);
}

function entryChosen({
  provider,
  model,
  effort,
  fallback,
  icon,
  personality,
}: ConfigAgentProfileChoice): Entry {
  return {
    provider: provider || null,
    model: model ?? null,
    effort: effort ?? null,
    fallback: entriesIn(fallback),
    icon: icon ?? null,
    personality: personality ?? null,
  };
}

/** The keys an entry has, in the order the configuration writes them. */
function keysOf({
  provider,
  model,
  effort,
  fallback,
  icon,
  personality,
}: Entry): Record<string, unknown> {
  return {
    ...(provider === null ? {} : { provider }),
    ...(model === null ? {} : { model }),
    ...(effort === null ? {} : { effort }),
    ...(fallback.length === 0 ? {} : { fallback: fallback.map(fallbackText) }),
    ...(icon === null ? {} : { icon }),
    ...(personality === null ? {} : { personality }),
  };
}

/** The edits of the profile `name` that turn `before` into `after`, one for each key that changes. */
function editsTo(before: Entry, after: Entry, name: string): ReadonlyArray<ConfigEdit> {
  const [was, is] = [keysOf(before), keysOf(after)];
  return Object.keys(after).flatMap((key): ConfigEdit[] => {
    const path = ["agent_profiles", name, key];
    if (sameValue(was[key], is[key])) {
      return [];
    }
    return key in is ? [{ op: "set", path, value: is[key] }] : [{ op: "unset", path }];
  });
}

function yamlOf(
  { provider, effort }: Entry,
  of: ProviderRule | null,
): ReadonlyArray<readonly [string, string]> {
  if (!of) {
    return [];
  }
  const keys = [
    ["provider", provider],
    ["model", ruleText(of.rule)],
    ["effort", effort],
  ] as const;
  return keys.flatMap(([key, value]) => (value === null ? [] : [[key, value] as const]));
}

/** `list` with the one at `at` and the next changing places, or as it is when one is missing. */
function swapped(list: ReadonlyArray<Fallback>, at: number): ReadonlyArray<Fallback> {
  const [one, other] = [list[at], list[at + 1]];
  return one === undefined || other === undefined ? list : list.toSpliced(at, 2, other, one);
}

function sameValue(a: unknown, b: unknown): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}
