// What a model picker shows and does, for every screen that has one: a row of New run
// (`../new-run/newRun`), the model a stopped run goes on with (`./nextModel`) and the rule of a
// runner in Settings (`./runnerSettings`). No RPC, no clock, no painting and no key names: a
// screen gives the time in and paints what comes out.
//
// `crates/render/src/model_picker.rs` is the twin the terminal and the desktop paint.
// `crates/testkit/data/new_run_script.json` and `model_picker_script.json` prove both: a rule
// every screen shares is a case there, and a change to one twin is a change to the other.
//
// A screen never builds one of these. It sends a `PickerAction` to the state of its own place and
// paints what that state gives back, the same pieces in the three:
//
// - `Section`s, one for each provider in the order the daemon lists them, whose `Row`s are what a
//   person picks. What a row stands for is its `picks`: a `ModelRef` for who starts a run, a rule
//   for who configures. A screen hands it back untouched in a `pick`.
// - A dock, always in the same place under the list: what the picked model is for and its
//   effort levels.
// - A `Footer`.
//
// The lists come from `provider.models`, which `ModelLists` says when to ask and with what: first
// for what the daemon already has, so the picker opens at once, then for the lists that are old,
// and for all of them only when a person looks for new models. The person's effort is remembered
// while they move between models that have it and models that do not, so passing over one that
// lacks it loses nothing.

import { counted } from "../../lib/words";
import type {
  Distinct,
  ExactModel,
  KnownCli,
  LaunchIssueView,
  Model,
  ProviderModelsView,
  ProviderStatusView,
  Refresh,
} from "../../protocol/generated";
import {
  ADAPTIVE,
  adapts,
  effortName,
  knownCli,
  knownEfforts,
  nameOf,
  providerName,
  takesLevel,
} from "./model";
import { HOUR_MS, sentence, timeAgo } from "./words";

/** What the search of a picker reads while it is empty. */
export const SEARCH_MODELS = "Search models";
/** The action of a `Footer`, taken with a `look_for_new`. */
export const LOOK_FOR_NEW_MODELS = "Look for new models";
/** What stands where a model would while nobody chose one. */
export const CHOOSE_A_MODEL = "Choose a model";
/** Why a model an organization refuses cannot be picked. */
export const NOT_ALLOWED = "Not allowed by your organization";
/** The heading over the levels of an `EffortView`. */
export const EFFORT = "Effort";
/** The note of a level that is the model's own. */
export const MODEL_DEFAULT = "Model default";
/** What a provider reads that starts in some of the steps a model is picked for. */
export const NOT_IN_EVERY_STEP = "Not in every step";

/** The code of a runner stopped by one it falls back to. */
export const FALLBACK_CANNOT_LAUNCH = "fallback_cannot_launch";
export const CHECKING = "Checking…";

/** Which model a row is. */
export interface ModelRef {
  readonly provider: string;
  /** `null` for what the provider runs when no version is known: `Antigravity default`. */
  readonly id: string | null;
}

/**
 * A model at an effort, as a picker holds it. Not an `ExactModel`: the version can be unknown, and
 * then its name is the words of the rule.
 */
export interface ModelChoice {
  readonly model: ModelRef;
  /** The CLI that runs it, for its mark. `null` for an agent Yunta knows nothing about. */
  readonly cli: KnownCli | null;
  /** `Opus 5.6`, or `Antigravity default`. */
  readonly name: string;
  readonly effort: string | null;
}

export function choiceOf({ provider, id, cli, name, effort }: ExactModel): ModelChoice {
  return { model: { provider, id }, cli: cli ?? null, name, effort: effort ?? null };
}

export function sameModel(a: ModelRef, b: ModelRef): boolean {
  return a.provider === b.provider && a.id === b.id;
}

/** What a person does in a picker. `P` is what its rows stand for. */
export type PickerAction<P = ModelRef> =
  /** Makes the search `text`. An empty one shows every section again. */
  | { readonly kind: "search"; readonly text: string }
  /** Opens the older versions of a provider, or closes them. */
  | { readonly kind: "fold_older"; readonly provider: string }
  | { readonly kind: "pick"; readonly picks: P }
  /** Enter in the search: picks the first row that can be. Nothing while the search is empty. */
  | { readonly kind: "take_first_match" }
  /**
   * Down in the list: the next row that can be picked, across providers, stopping at the last. The
   * first one when none on screen is picked.
   */
  | { readonly kind: "pick_next" }
  | { readonly kind: "pick_previous" }
  | { readonly kind: "take_effort"; readonly level: string }
  /** The next level of the picked model, stopping at its last. */
  | { readonly kind: "raise_effort" }
  | { readonly kind: "lower_effort" }
  /** Takes a `take_own` note. */
  | { readonly kind: "take_own_effort" }
  /** Asks every CLI for its models: `LOOK_FOR_NEW_MODELS`. */
  | { readonly kind: "look_for_new" };

/** One provider of a picker, with `rows` that stand for `P`. */
export interface Section<P = ModelRef> {
  readonly provider: string;
  /** `Claude Code`: said once here, not in every row. */
  readonly name: string;
  readonly cli: KnownCli | null;
  /**
   * What a person should know of the provider before they pick: `Not installed`, `Ran out of
   * quota 20 min ago`, `List from 2 hours ago`.
   */
  readonly status: string | null;
  /** Empty when no session starts on the provider: the section is its heading alone. */
  readonly rows: ReadonlyArray<Row<P>>;
  /** Under the rows. */
  readonly older: Older<P> | null;
  /**
   * `12 not allowed by your organization`, the last line and no row: said once for all of them. A
   * search finds each one, with that reason under it.
   */
  readonly refused: string | null;
}

/** The versions a newer one of their family replaced, folded. */
export interface Older<P = ModelRef> {
  /** `9 older versions`, which a `fold_older` opens and closes. */
  readonly label: string;
  /** It opens by itself around the picked one. */
  readonly open: boolean;
  /** Empty while it is closed. */
  readonly rows: ReadonlyArray<Row<P>>;
}

export interface Row<P = ModelRef> {
  readonly picks: P;
  /** `Opus 5.6`: the section says the provider. */
  readonly label: string;
  /** `Workflow default`, `Was in use`, or the version a rule stands for: `5.6`. */
  readonly tag: string | null;
  readonly picked: boolean;
  /** Why it cannot be picked, to read under it. */
  readonly forbidden: string | null;
}

/** What a picker says of the picked model. */
export interface Dock {
  readonly about: About;
  readonly effort: EffortView;
}

export type About =
  /** What the model is for, or what to do while none is picked. */
  | { readonly kind: "words"; readonly text: string }
  /** Its ID, to read as code: its provider says nothing else of it. */
  | { readonly kind: "id"; readonly text: string };

/** The effort levels of the picked model, under `EFFORT`. */
export type EffortView =
  /** No model is picked, or nobody says which levels it has. */
  | { readonly kind: "unsaid" }
  /** `Haiku 4.5 has no effort levels.` */
  | { readonly kind: "none"; readonly words: string }
  | {
      readonly kind: "levels";
      /** Weakest first. */
      readonly levels: ReadonlyArray<EffortLevel>;
      readonly note: EffortNote | null;
    };

export interface EffortLevel {
  /** What a `take_effort` takes: `xhigh`. */
  readonly level: string;
  /** `Extra high`. */
  readonly label: string;
  readonly picked: boolean;
}

/** The one thing said beside `EFFORT`. */
export type EffortNote =
  | { readonly kind: "says"; readonly words: string }
  /** `Model default is High`, an action: a `take_own_effort`. */
  | { readonly kind: "take_own"; readonly words: string };

/** The last line of a picker. */
export interface Footer {
  /** `Applies to this run only.` */
  readonly scope: string;
  /** `Checked 2 min ago`, beside `LOOK_FOR_NEW_MODELS`. */
  readonly checked: string;
  /** The lists are on their way. */
  readonly checking: boolean;
}

/** A whole picker over exact models. */
export interface ModelsView {
  readonly search: string;
  readonly sections: ReadonlyArray<Section>;
  /** `No model matches “x”.`, in place of the sections. */
  readonly noMatch: string | null;
  readonly dock: Dock;
  readonly footer: Footer;
}

/** Every row on screen, in order: the ones of an open fold too. */
export function shownRows<P>(section: Section<P>): ReadonlyArray<Row<P>> {
  return [...section.rows, ...(section.older?.rows ?? [])];
}

/**
 * The lists of models a screen picks from, and which question about them is on its way.
 *
 * Every method that gives a `Refresh` gives the `provider.models` to send now. Its answer goes
 * to `listed` and its error to `unanswered`, with the question it answers.
 */
export class ModelLists {
  /** `null` until the daemon says which providers there are. */
  private lists: ReadonlyArray<ProviderModelsView> | null = null;
  private asked: Refresh | null = null;

  /** A person comes to a place that shows models. */
  opened(): Refresh | null {
    if (this.asked !== null) {
      return null;
    }
    this.asked = this.lists === null ? "never" : "when_old";
    return this.asked;
  }

  /** A person looks for new models. Nothing to send while that is already on its way. */
  lookForNew(): Refresh | null {
    if (this.asked === "now") {
      return null;
    }
    this.asked = "now";
    return this.asked;
  }

  /**
   * The daemon answered `asked`. The first answer is what the daemon had, so the lists that are old
   * are asked for next. One that lands after a later question was answered is older than what is
   * here, and changes nothing.
   */
  listed(asked: Refresh, lists: ReadonlyArray<ProviderModelsView>): Refresh | null {
    const waited = this.asked;
    if (waited === null) {
      return null;
    }
    this.lists = lists;
    if (waited !== asked) {
      return null;
    }
    this.asked = asked === "never" ? "when_old" : null;
    return this.asked;
  }

  /** `asked` got no answer. What the lists said stays, and coming back asks again. */
  unanswered(asked: Refresh): void {
    if (this.asked === asked) {
      this.asked = null;
    }
  }

  /** The connection dropped with a question on its way, which never gets its answer. */
  connectionDropped(): void {
    this.asked = null;
  }

  isChecking(): boolean {
    return this.asked !== null;
  }

  /** Whether the first answer is on its way: nothing here comes from the daemon yet. */
  waitsForTheFirst(): boolean {
    return this.lists === null && this.asked !== null;
  }

  /** The providers, in the order the daemon gives them. */
  providers(): ReadonlyArray<ProviderModelsView> {
    return this.lists ?? [];
  }

  /** The list of the provider that a runner which writes `provider` runs on. */
  of(provider: string): ProviderModelsView | null {
    const answers = ({ provider: own, aliases }: ProviderModelsView) =>
      own === provider || (aliases ?? []).includes(provider);
    return this.providers().find(answers) ?? null;
  }

  /** `provider` by the name of its list, or as it is while no list answers to it. */
  listedAs(provider: string): string {
    return this.of(provider)?.provider ?? provider;
  }

  /**
   * The name that takes a runner to the listed `provider`: that of the CLI whose place it takes,
   * which means the same on a machine without that profile.
   */
  toWrite(provider: string): string {
    const aliases = this.of(provider)?.aliases ?? [];
    return aliases.find((name) => knownCli(name) === name) ?? provider;
  }

  /** The model `model` is, when its provider lists it. */
  model({ provider, id }: ModelRef): Model | null {
    return this.of(provider)?.models.find((model) => model.id === id) ?? null;
  }

  /** Whether the organization refuses `model`. */
  refuses({ provider, id }: ModelRef): boolean {
    return id !== null && (this.of(provider)?.refused ?? []).includes(id);
  }

  /**
   * The model and effort `model` is picked at when `wanted` is asked for, and what to say when the
   * model does not have that level. It keeps one that nobody says it lacks.
   */
  fit(model: ModelRef, wanted: string | null): Fit | null {
    const list = this.of(model.provider);
    if (!list || model.id === null) {
      return null;
    }
    const cli = list.cli ?? null;
    const listed = this.model(model);
    const name = listed?.name ?? nameOf(cli, model.id);
    const levels = this.levels(model);
    const keeps = wanted !== null && (!levels || takesLevel(levels.all, wanted));
    const effort = keeps ? wanted : (listed?.default_effort ?? null);
    const lacks = wanted !== null && effort !== wanted && (listed?.efforts ?? []).length > 0;
    const uses = effort === null ? "its own level" : effortName(effort);
    return {
      choice: { model, cli, name, effort },
      note: lacks ? `${name} has no ${effortName(wanted)}, so it uses ${uses}` : null,
    };
  }

  /**
   * The levels of `model`: its own, or every one its CLI knows when nobody says them. `null` for an
   * agent Yunta knows nothing about.
   */
  levels(model: ModelRef): Levels | null {
    const list = this.of(model.provider);
    if (!list || model.id === null) {
      return null;
    }
    const listed = this.model(model);
    const all = listed?.efforts ?? (list.cli ? knownEfforts(list.cli) : null);
    return all && { all, own: listed?.default_effort ?? null, adapts: adapts(all) };
  }

  /**
   * The models of `provider` in the order they are tried when no person chooses one: its default,
   * then the ones it lists.
   */
  modelsToTry(provider: string): ReadonlyArray<ModelRef> {
    const list = this.of(provider);
    const byDefault = list?.default_model == null ? [] : [list.default_model];
    const listed = (list?.models ?? []).map((model) => model.id);
    return [...byDefault, ...listed].map((id) => ({ provider, id }));
  }

  footer(scope: string, now: number): Footer {
    const checking = this.isChecking();
    const moments = this.providers().flatMap((list) => list.checked_at ?? []);
    const newest = moments.length > 0 ? `Checked ${timeAgo(Math.max(...moments), now)}` : null;
    return { scope, checked: checking ? CHECKING : (newest ?? "Not checked yet"), checking };
  }
}

/** A model as `ModelLists.fit` picks it. */
export interface Fit {
  readonly choice: ModelChoice;
  readonly note: string | null;
}

export interface Levels {
  readonly all: ReadonlyArray<string>;
  /** The one it uses when none is asked for, when its CLI says it. */
  readonly own: string | null;
  /** Whether `ADAPTIVE` has every level it chooses among. */
  readonly adapts: boolean;
}

/** Whether sessions start on a provider, for what a picker is opened over. */
export type Starts =
  | { readonly kind: "yes" }
  /** They start in some of the steps picked for. The others keep what they have. */
  | { readonly kind: "in_some_steps" }
  /** Why they do not on this machine, for a pick that can be for another one: its models stay. */
  | { readonly kind: "not_here"; readonly why: string }
  /** Why they do not, in a few words. */
  | { readonly kind: "no"; readonly why: string };

export const STARTS: Starts = { kind: "yes" };

/** One provider as a screen knows it before any list arrives, and what stops it. */
export interface Provider {
  readonly id: string;
  readonly name: string;
  readonly cli: KnownCli | null;
  readonly starts: Starts;
  readonly outOfQuotaAt: number | null;
}

/** Another reviewer of a step, whose model limits what this one can take. */
export interface OtherReviewer {
  readonly role: string | null;
  readonly model: ModelChoice;
  readonly mustDifferIn: Distinct;
}

/** The name of a launch issue that has one. */
const NAME_OF_STOP: Partial<Record<string, string>> = {
  provider_binary_not_found: "Not installed",
  provider_login_missing: "Not signed in",
  policy_provider_denied: NOT_ALLOWED,
  [FALLBACK_CANNOT_LAUNCH]: "Fallback not available",
};

/** What a launch issue says in two or three words, or its own message. */
export const wordsOfStop = ({ code, message }: LaunchIssueView): string =>
  NAME_OF_STOP[code] ?? sentence(message);

/** Whether a provider can be used, beside its name in a list of them. An issue with no name of its
 *  own is `Not ready`, because whoever lists the provider tells its issues in full. */
export function wordsOfProvider({ issues }: ProviderStatusView): string {
  const [issue] = issues ?? [];
  return issue ? (NAME_OF_STOP[issue.code] ?? "Not ready") : "Available";
}

/** Why no session starts on each provider `provider.status` says has something to fix. */
export function wordsOfStops(
  providers: ReadonlyArray<ProviderStatusView>,
): ReadonlyMap<string, string> {
  const stops = new Map<string, string>();
  for (const { id, issues } of providers) {
    const [issue] = issues ?? [];
    if (issue) {
      stops.set(id, wordsOfStop(issue));
    }
  }
  return stops;
}

/** What a picker is opened over. */
export class Offer {
  readonly lists: ModelLists;
  /** The choice in force. */
  readonly picked: ModelChoice | null;
  /** A model that keeps its row, with its tag, whether a list has it or not. */
  readonly tagged: { readonly choice: ModelChoice; readonly tag: string } | null;
  /** Models that have no row, because what the picker adds to has them. */
  private readonly without: ReadonlyArray<ModelRef>;
  private readonly known: ReadonlyArray<Provider>;
  private readonly others: ReadonlyArray<OtherReviewer>;
  private readonly now: number;

  constructor(over: {
    readonly lists: ModelLists;
    readonly providers?: ReadonlyArray<Provider>;
    readonly others?: ReadonlyArray<OtherReviewer>;
    readonly picked?: ModelChoice | null;
    readonly tagged?: { readonly choice: ModelChoice; readonly tag: string } | null;
    readonly without?: ReadonlyArray<ModelRef>;
    readonly now: number;
  }) {
    this.lists = over.lists;
    this.known = over.providers ?? [];
    this.others = over.others ?? [];
    this.picked = over.picked ?? null;
    this.tagged = over.tagged ?? null;
    this.without = over.without ?? [];
    this.now = over.now;
  }

  /**
   * The providers of the lists, in their order, then the ones the screen knows that no list names
   * yet.
   */
  providers(): ReadonlyArray<Provider> {
    const ofLists = this.lists.providers().map((list): Provider => {
      const known = this.knownAs(list.provider);
      const ranOut = [list.out_of_quota_at, known?.outOfQuotaAt].filter((at) => at != null);
      return {
        id: list.provider,
        name: list.provider_name,
        cli: list.cli ?? null,
        starts: known?.starts ?? STARTS,
        outOfQuotaAt: ranOut.length > 0 ? Math.max(...ranOut) : null,
      };
    });
    return [...ofLists, ...this.known.filter((known) => !this.lists.of(known.id))];
  }

  providerName({ model, cli }: ModelChoice): string {
    const { provider } = model;
    const name = this.lists.of(provider)?.provider_name ?? this.knownAs(provider)?.name;
    return name ?? providerName(provider, cli);
  }

  cliOf(provider: string): KnownCli | null {
    return (this.lists.of(provider) ?? this.knownAs(provider))?.cli ?? null;
  }

  status({ id, starts, outOfQuotaAt }: Provider): string | null {
    if (starts.kind === "no" || starts.kind === "not_here") {
      return starts.why;
    }
    if (starts.kind === "in_some_steps") {
      return NOT_IN_EVERY_STEP;
    }
    if (outOfQuotaAt !== null) {
      return `Ran out of quota ${timeAgo(outOfQuotaAt, this.now)}`;
    }
    const list = this.lists.of(id);
    if (!list?.models.length && this.lists.isChecking()) {
      return CHECKING;
    }
    const checked = list?.checked_at;
    const isOld = checked != null && this.now - checked >= HOUR_MS;
    return isOld ? `List from ${timeAgo(checked, this.now)}` : null;
  }

  /** Why `model` cannot be picked here. */
  forbids(model: ModelRef, cli: KnownCli | null): string | null {
    const { provider, id } = model;
    if (id === null) {
      return null;
    }
    if (this.lists.refuses(model)) {
      return NOT_ALLOWED;
    }
    for (const { role, model: theirs, mustDifferIn } of this.others) {
      const who = role ?? "Another reviewer";
      if (mustDifferIn === "model") {
        if (theirs.model.id === id) {
          return `${who} uses it, and this step asks for different models`;
        }
      } else if (theirs.model.provider === provider || (cli !== null && theirs.cli === cli)) {
        const runsOn = this.providerName(theirs);
        return `${who} runs on ${runsOn}, and this step asks for different providers`;
      }
    }
    return null;
  }

  /** Whether `model` has a row here, one that can be picked or one that says why it cannot. */
  has(model: ModelRef): boolean {
    return !this.without.some((left) => sameModel(left, model));
  }

  private knownAs(provider: string): Provider | null {
    return this.known.find((known) => known.id === provider) ?? null;
  }
}

/** Whose effort levels `OpenPicker.effort` says. */
export type EffortsOf =
  /** A run fixes one level. */
  | "run"
  /** A rule can also choose by the task, with `ADAPTIVE`. */
  | "rule"
  /** One that leaves the level to the model. */
  | "rule_that_writes_none";

/** Which way a step goes: to the next row or level, or to the one before. */
export type Way = "next" | "previous";

/** What a person takes in a picker of exact models. */
export type Taken =
  | { readonly kind: "model"; readonly model: ModelRef }
  | { readonly kind: "effort"; readonly level: string };

/** What a person does with a picker while it is open. Opening it again starts clean. */
export class OpenPicker {
  searched = "";
  /** What to say of the last pick, until the next one. */
  note: string | null = null;
  /** The providers whose older versions the person opened. */
  private readonly unfolded = new Set<string>();

  constructor(
    /** The effort they want, whatever model they pass over. */
    public wanted: string | null,
  ) {}

  /** The search as it is matched, or `null` while it is empty. */
  needle(): string | null {
    return this.searched.trim().toLowerCase() || null;
  }

  foldOlder(provider: string): void {
    if (!this.unfolded.delete(provider)) {
      this.unfolded.add(provider);
    }
  }

  /**
   * The providers on screen and their models: the newest of each family first, then the fold of the
   * others. A search shows every match flat, the ones the organization refuses too.
   */
  sections(offer: Offer): ReadonlyArray<Section> {
    return offer
      .providers()
      .map((provider) => this.section(offer, provider))
      .filter((section) => section !== null);
  }

  section(offer: Offer, provider: Provider): Section | null {
    const needle = this.needle();
    const { id, name, cli, starts } = provider;
    const heading = { provider: id, name, cli, status: offer.status(provider), refused: null };
    if (starts.kind === "no") {
      return needle === null ? { ...heading, rows: [], older: null } : null;
    }
    const row = (model: Model) => rowOf(offer, { provider: id, id: model.id }, cli, model.name);
    const models = offer.lists.of(id)?.models ?? [];
    const has = ({ picks }: Row) => offer.has(picks);
    const replaced = models
      .filter((model) => !model.latest)
      .map(row)
      .filter(has);
    const newest = [
      ...unlistedRows(offer, provider),
      ...models.filter((model) => model.latest).map(row),
    ].filter(has);
    if (needle !== null) {
      const matching = [...newest, ...replaced].filter(({ picks, label }) =>
        `${name} ${label} ${picks.id ?? ""}`.toLowerCase().includes(needle),
      );
      return matching.length > 0 ? { ...heading, rows: matching, older: null } : null;
    }
    const stays = ({ picks, tag, picked }: Row) =>
      picked || tag !== null || !offer.lists.refuses(picks);
    const rows = newest.filter(stays);
    const older = replaced.filter(stays);
    const refused = newest.length + replaced.length - rows.length - older.length;
    const open = this.unfolded.has(id) || older.some((each) => each.picked);
    const label = counted(older.length, "older version", "older versions");
    const fold = older.length === 0 ? null : { label, open, rows: open ? older : [] };
    const section = { ...heading, rows, older: fold };
    const hasLess = models.some((model) => !offer.has({ provider: id, id: model.id }));
    if (hasLess && rows.length === 0 && fold === null) {
      // The rest of its models are taken, so the provider itself is not what is refused.
      return refused === 0 ? null : { ...section, refused: wordsOfRefused(refused) };
    }
    return leavingOut(section, refused);
  }

  /** What it says when the search leaves no row. */
  noMatch<P>(sections: ReadonlyArray<Section<P>>): string | null {
    const none = this.needle() !== null && sections.length === 0;
    return none ? `No model matches “${this.searched.trim()}”.` : null;
  }

  dock(offer: Offer, nothingPicked: string): Dock {
    const { picked } = offer;
    if (!picked) {
      return { about: { kind: "words", text: nothingPicked }, effort: { kind: "unsaid" } };
    }
    return { about: aboutChoice(offer, picked), effort: this.effort(offer.lists, picked, "run") };
  }

  /** The levels of `choice` with the one in force and one note. */
  effort(lists: ModelLists, choice: ModelChoice, of: EffortsOf): EffortView {
    const levels = lists.levels(choice.model);
    if (!levels) {
      return { kind: "unsaid" };
    }
    if (levels.all.length === 0) {
      return { kind: "none", words: `${choice.name} has no effort levels.` };
    }
    return {
      kind: "levels",
      levels: offeredLevels(levels, of).map((level) => ({
        level,
        label: effortName(level),
        picked: choice.effort === level,
      })),
      note: this.effortNote(choice.effort, levels.own, of),
    };
  }

  private effortNote(inForce: string | null, own: string | null, of: EffortsOf): EffortNote | null {
    const says = (words: string): EffortNote => ({ kind: "says", words });
    if (this.note !== null) {
      return says(this.note);
    }
    const chosen = inForce === null ? undefined : WORDS_OF_LEVEL[inForce];
    if (chosen !== undefined) {
      return says(chosen);
    }
    if (of === "rule_that_writes_none") {
      return says(MODEL_DEFAULT);
    }
    if (inForce === null) {
      return null;
    }
    if (own === null) {
      return of === "rule" ? { kind: "take_own", words: MODEL_DEFAULT } : null;
    }
    return inForce === own
      ? says(MODEL_DEFAULT)
      : { kind: "take_own", words: `Model default is ${effortName(own)}` };
  }

  /**
   * What `action` takes over `offer`, for a picker of exact models. `null` when it lands on nothing,
   * and for the actions that take nothing: the search, the folds and the lists.
   */
  taken(action: PickerAction, offer: Offer): Taken | null {
    const takes = (model: ModelRef | null): Taken | null => model && { kind: "model", model };
    const levels = offer.picked && offer.lists.levels(offer.picked.model);
    const level = (way: Way): Taken | null => {
      const inForce = offer.picked?.effort ?? null;
      const beside = levels && levelBeside(levels, "run", inForce, way);
      return beside === null ? null : { kind: "effort", level: beside };
    };
    switch (action.kind) {
      case "pick": {
        const forbidden = offer.forbids(action.picks, offer.cliOf(action.picks.provider));
        return forbidden === null ? takes(action.picks) : null;
      }
      case "take_first_match":
        return takes(this.firstMatch(this.sections(offer)));
      case "pick_next":
        return takes(beside(this.sections(offer), "next"));
      case "pick_previous":
        return takes(beside(this.sections(offer), "previous"));
      case "take_effort":
        return { kind: "effort", level: action.level };
      case "raise_effort":
        return level("next");
      case "lower_effort":
        return level("previous");
      case "take_own_effort":
        return levels?.own == null ? null : { kind: "effort", level: levels.own };
      case "search":
      case "fold_older":
      case "look_for_new":
        return null;
    }
  }

  /** The first row a search leaves that can be picked. */
  firstMatch<P>(sections: ReadonlyArray<Section<P>>): P | null {
    if (this.needle() === null) {
      return null;
    }
    return sections.flatMap(shownRows).find((row) => row.forbidden === null)?.picks ?? null;
  }
}

/**
 * `section` when the organization keeps `count` rows out of it, which it says beside the rest, or in
 * place of what the provider says when nothing is left to pick.
 */
export function leavingOut<P>(section: Section<P>, count: number): Section<P> {
  if (count === 0) {
    return section;
  }
  return section.rows.length === 0 && section.older === null
    ? { ...section, status: NOT_ALLOWED }
    : { ...section, refused: wordsOfRefused(count) };
}

function wordsOfRefused(count: number): string {
  return `${count} not allowed by your organization`;
}

/** What the levels do that no other model's default says. */
const WORDS_OF_LEVEL: Readonly<Record<string, string>> = {
  ultra: "Ultra: maximum reasoning, and it hands out tasks by itself.",
  persistent: "Persistent: keeps working on long tasks.",
  [ADAPTIVE]: "Adaptive: low, medium or high, depending on each task.",
};

function rowOf(offer: Offer, picks: ModelRef, cli: KnownCli | null, label: string): Row {
  const { picked, tagged } = offer;
  return {
    picks,
    label,
    tag: tagged && sameModel(tagged.choice.model, picks) ? tagged.tag : null,
    picked: picked !== null && sameModel(picked.model, picks),
    forbidden: offer.forbids(picks, cli),
  };
}

/**
 * The rows of `provider` its list does not have: the tagged model and the picked one, so a person
 * sees what is in force and can come back to it. A provider that lists nothing shows what it runs
 * by default, which a run can name only when the provider says its ID.
 */
function unlistedRows(offer: Offer, { id, name, cli }: Provider): ReadonlyArray<Row> {
  const rows: Row[] = [];
  for (const choice of [offer.tagged?.choice, offer.picked]) {
    const here = choice?.model.provider === id && !offer.lists.model(choice.model);
    if (here && !rows.some((row) => sameModel(row.picks, choice.model))) {
      rows.push(rowOf(offer, choice.model, cli, choice.name));
    }
  }
  const list = offer.lists.of(id);
  if (!list || list.models.length > 0 || rows.length > 0) {
    return rows;
  }
  if (list.default_model != null) {
    const picks = { provider: id, id: list.default_model };
    return [rowOf(offer, picks, cli, nameOf(cli, list.default_model))];
  }
  if (offer.lists.isChecking()) {
    return [];
  }
  const unnamed = rowOf(offer, { provider: id, id: null }, cli, `${name} default`);
  return [{ ...unnamed, forbidden: list.note ?? `${name} doesn't say which version it is` }];
}

function aboutChoice(offer: Offer, choice: ModelChoice): About {
  const about = offer.lists.model(choice.model)?.about;
  if (about != null) {
    return { kind: "words", text: about };
  }
  if (choice.model.id !== null) {
    return { kind: "id", text: choice.model.id };
  }
  const provider = offer.providerName(choice);
  const text =
    choice.name === `${provider} default`
      ? `${provider} decides the model and doesn't say which.`
      : `${provider} has not said which version that is.`;
  return { kind: "words", text };
}

export function offeredLevels(levels: Levels, of: EffortsOf): ReadonlyArray<string> {
  return of !== "run" && levels.adapts ? [ADAPTIVE, ...levels.all] : levels.all;
}

/** The row a step from the picked one lands on, over the rows that cannot be picked. */
export function beside<P>(sections: ReadonlyArray<Section<P>>, way: Way): P | null {
  const rows = sections.flatMap(shownRows);
  const can = (row: Row<P>) => row.forbidden === null;
  const at = rows.findIndex((row) => row.picked);
  if (at < 0) {
    return rows.find(can)?.picks ?? null;
  }
  const found = way === "next" ? rows.slice(at + 1).find(can) : rows.slice(0, at).findLast(can);
  return found?.picks ?? null;
}

/** The level a step from `inForce` lands on, stopping at the ends. */
export function levelBeside(
  levels: Levels,
  of: EffortsOf,
  inForce: string | null,
  way: Way,
): string | null {
  const offered = offeredLevels(levels, of);
  const at = inForce === null ? -1 : offered.indexOf(inForce);
  const to =
    at < 0 ? 0 : way === "next" ? Math.min(at + 1, offered.length - 1) : Math.max(at - 1, 0);
  return offered[to] ?? null;
}
