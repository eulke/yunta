// What the window and the record say of what was used: the meter and its parts, who pays, what each
// model and each step took, and what is left of the plans behind them. No painting and no reads.
//
// The daemon measures and words a meter, and sends every other amount as figures. A length is an
// amount against another one (`Bar`), never pixels. What a bar shows to the eye, its `reader` says
// to who hears the screen.
//
// `crates/render/src/usage.rs` is its twin, which the terminal and the desktop read.
// `crates/testkit/data/usage_words.json` holds what both say, and `usageWords.test.tsx` proves it.

import {
  formatCount,
  formatDollars,
  formatLimit,
  formatTokens,
  microsOf,
  writeDollars,
  writeTokens,
} from "../../lib/format";
import { levelAt } from "../../lib/meterLevel";
import { counted } from "../../lib/words";
import type {
  CostByKind,
  KnownCli,
  Measure,
  Meter,
  MeterLevel,
  ModelUsageView,
  ProviderQuotasView,
  QuotaWindow,
  RunView,
  SessionView,
  SpendLimit,
  TokenTotals,
  UsageView,
  Used,
} from "../../protocol/generated";
import { nameOf } from "../models/model";
import { listed } from "../models/words";

/** Beside figures that are the least they can be. */
export const UNCERTAIN =
  "A provider did not say what one of its turns used, so the figures can be higher.";
/** Where the daemon took dollars out. */
export const PRICES_HIDDEN = "Your organization hides prices.";

// ---- A meter.

/** What `used` comes to in `measure`: millionths of a dollar, or tokens. */
export function amountIn(measure: Measure, used: Used): number {
  return measure === "cost" ? microsOf(used.cost) : used.tokens;
}

/**
 * What the limit that the bar of `meter` is drawn against counts. For who may not see prices the
 * bar of a cost is a share, which is no amount of tokens.
 */
export function drawnAgainst({ bar, measure, limit }: Meter): Measure | null {
  if (!bar) return null;
  return measure === "tokens" && limit.tokens === bar.limit ? "tokens" : "cost";
}

export interface NamedAmount {
  readonly name: "Spent" | "In progress" | "Reserved" | "Left" | "Limit";
  /** `$16.75`, `$25 or 40M tokens`. */
  readonly says: string;
}

/** The amounts of `meter` by name, the ones that say something. */
export function partsOf(meter: Meter): readonly NamedAmount[] {
  const { measure, left } = meter;
  const used = (amount: Used) => (amountIn(measure, amount) > 0 ? usedIn(measure, amount) : null);
  const reserved = amountIn(measure, meter.reserved);
  const named = [
    ["Spent", used(meter.spent)],
    ["In progress", used(meter.in_progress)],
    ["Reserved", reserved > 0 ? withUnit(measure, rounded(measure, reserved)) : null],
    ["Left", left ? leftSays(measure, left) : null],
    ["Limit", formatLimit(meter.limit)],
  ] as const;
  return named.flatMap(([name, says]) => (says === null ? [] : [{ name, says }]));
}

/** What is left under the name `Left`, with the unit the other amounts have beside it. */
function leftSays(measure: Measure, says: string): string {
  const left = says.replace(/ left$/, "");
  if (left.endsWith(" over")) return `${withUnit(measure, left.slice(0, -" over".length))} over`;
  return /\d/.test(left) ? withUnit(measure, left) : left;
}

/** An amount nobody spent, which has no cents when it is whole: `$4`, `1.20M`. */
function rounded(measure: Measure, amount: number): string {
  return measure === "cost" ? formatDollars(amount).replace(/\.00$/, "") : formatTokens(amount);
}

/** What was used, in dollars where it has a price: `$16.75`, `$16.75 + 2.10M tokens`. */
export function usedSays(used: Used): string {
  return usedIn(hasNoPrice(used) ? "tokens" : "cost", used);
}

/** Nobody puts a price on any of its tokens. A model at `$0` has one. */
function hasNoPrice({ cost, tokens, unpriced_tokens: unpriced = 0 }: Used): boolean {
  return unpriced > 0 && unpriced >= tokens && microsOf(cost) === 0;
}

function usedIn(measure: Measure, used: Used): string {
  const amount = amountIn(measure, used);
  if (measure === "tokens") return tokensSay(amount);
  const unpriced = used.unpriced_tokens ?? 0;
  return `${formatDollars(amount)}${unpriced > 0 ? ` + ${tokensSay(unpriced)}` : ""}`;
}

function tokensSay(count: number): string {
  return withUnit("tokens", formatTokens(count));
}

function withUnit(measure: Measure, amount: string): string {
  return measure === "cost" ? amount : `${amount} tokens`;
}

/** What people granted along the run: `The limit was raised by $7.` */
export function raisedSays({ cost, tokens }: SpendLimit): string | null {
  const amounts = [
    ...(cost == null ? [] : [writeDollars(microsOf(cost))]),
    ...(tokens == null ? [] : [withUnit("tokens", writeTokens(tokens))]),
  ];
  return amounts.length > 0 ? `The limit was raised by ${listed(amounts)}.` : null;
}

/** What `meter` counts as used, the turn under way included. */
function usedOf({ spent, in_progress }: Meter): Used {
  return {
    cost: dollarsOf(microsOf(spent.cost) + microsOf(in_progress.cost)),
    tokens: spent.tokens + in_progress.tokens,
    unpriced_tokens: (spent.unpriced_tokens ?? 0) + (in_progress.unpriced_tokens ?? 0),
  };
}

/** Millionths of a dollar as the wire writes them. */
function dollarsOf(micros: number): string {
  const digits = String(micros).padStart(7, "0");
  return `${digits.slice(0, -6)}.${digits.slice(-6)}`;
}

function isNothing({ cost, tokens }: Used): boolean {
  return microsOf(cost) === 0 && tokens === 0;
}

// ---- Who pays.

/** Who pays what `usage` says. `null` when it has no dollars to speak of. */
export function whoPays({ meter, billing }: UsageView): string | null {
  if (!meter) return null;
  if (billing === "api_key") return "Billed to your API key";
  if (microsOf(usedOf(meter).cost) === 0) return null;
  return billing === "plan" ? "At API prices, not billed by your plans" : "At API prices";
}

/** What to know of the figures of `usage`, a sentence each. */
export function notesOn(usage: UsageView): readonly string[] {
  const pays = whoPays(usage);
  const raised = raisedSays(usage.granted ?? {});
  return [
    ...(pays ? [`${pays}.`] : []),
    ...(raised ? [raised] : []),
    ...(usage.meter?.at_least ? [UNCERTAIN] : []),
  ];
}

// ---- How much, as a length.

export type TokenKind = "cache_read" | "new_input" | "cache_write" | "output";

/** The kinds of token, from the cheapest to the dearest. */
export const TOKEN_KINDS: readonly {
  readonly kind: TokenKind;
  readonly name: string;
  readonly tokens: (of: TokenTotals) => number;
  readonly cost: (of: CostByKind) => string;
}[] = [
  {
    kind: "cache_read",
    name: "Cache read",
    tokens: ({ cache_read }) => cache_read,
    cost: ({ cache_read }) => cache_read,
  },
  {
    kind: "new_input",
    name: "New input",
    tokens: ({ uncached_input }) => uncached_input,
    cost: ({ input }) => input,
  },
  {
    kind: "cache_write",
    name: "Cache write",
    tokens: ({ cache_write }) => cache_write,
    cost: ({ cache_write }) => cache_write,
  },
  {
    kind: "output",
    name: "Output",
    tokens: ({ output }) => output,
    cost: ({ output }) => output,
  },
];

/** An amount as a length: its parts against `of`, all in one unit. */
export interface Bar {
  /** What it comes to: `8.68M tokens`, `$16.75`. */
  readonly says: string;
  readonly parts: readonly BarPart[];
  /** What a full bar stands for. */
  readonly of: number;
  /** All of it as one sentence, for who hears it. */
  readonly reader: string;
}

export interface BarPart {
  /** `null` when it is no kind of token, and when nobody tells them apart. */
  readonly kind: TokenKind | null;
  readonly amount: number;
  /** What a person reads on it: `Cache read 7,912,807`, `Visit 1, $4.05, 2 sessions, Fable 5.2`. */
  readonly says: string;
}

/** How long a bar is, in the unit of what a full one stands for. */
export function lengthOf({ parts }: Bar): number {
  return sum(parts.map(({ amount }) => amount));
}

/** The bar of `kinds`, or of one part with no kind when nobody told them apart. */
function barOfKinds(says: string, whole: number, kinds: readonly BarPart[], of: number): Bar {
  const told = kinds.filter(({ amount }) => amount > 0);
  const reader = [says, ...told.map((part) => within(part.says))].join(", ");
  return { says, parts: told.length > 0 ? told : wholePart(whole, says), of, reader };
}

function wholePart(amount: number, says: string): readonly BarPart[] {
  return amount > 0 ? [{ kind: null, amount, says }] : [];
}

/** `text` after a comma: only its first letter changes, because a model keeps its name. */
function within(text: string): string {
  return text.charAt(0).toLowerCase() + text.slice(1);
}

export interface InProgress {
  /** `in progress` when all of it is, `$2.00 in progress` when a part of it is. */
  readonly says: string;
  /** In the unit of the bar of each measure. */
  readonly amount: Readonly<Record<Measure, number>>;
}

/** What one model used, on two bars at the scale of everything the run used. */
export interface ModelRow {
  /** Its provider and its ID. Two providers can have one name, and two IDs too. */
  readonly key: string;
  readonly provider_name: string;
  readonly cli: KnownCli | null;
  readonly model_name: string;
  /** `15 sessions`. */
  readonly sessions: string;
  /** `$16.75`, `4.10M tokens`. */
  readonly used: string;
  /** How much of it the turns under way used. `null` when that is nothing. */
  readonly in_progress: InProgress | null;
  readonly tokens: Bar;
  /** `null` when none of it has a price, and for who may not see prices. */
  readonly cost: Bar | null;
}

/** What each model used, in the daemon's order. */
export function byModel(models: readonly ModelUsageView[]): readonly ModelRow[] {
  const allTokens = sum(models.map(({ tokens }) => totalOf(tokens)));
  const allCost = sum(models.map(({ used }) => microsOf(used.cost)));
  return models.map((model) => {
    const tokens = totalOf(model.tokens);
    const cost = microsOf(model.used.cost);
    const { cost_by_kind: byKind } = model;
    return {
      key: `${model.provider}/${model.model}`,
      provider_name: model.provider_name,
      cli: model.cli ?? null,
      model_name: model.model_name,
      sessions: counted(model.sessions, "session", "sessions"),
      used: usedSays(model.used),
      in_progress: inProgressOf(model.in_progress, model.used),
      tokens: barOfKinds(
        tokensSay(tokens),
        tokens,
        TOKEN_KINDS.map(({ kind, name, tokens: of }) => {
          const amount = of(model.tokens);
          return { kind, amount, says: `${name} ${formatCount(amount)}` };
        }),
        allTokens,
      ),
      cost:
        cost === 0
          ? null
          : barOfKinds(
              formatDollars(cost),
              cost,
              TOKEN_KINDS.map(({ kind, name, cost: of }) => {
                const amount = byKind ? microsOf(of(byKind)) : 0;
                return { kind, amount, says: `${name} ${formatDollars(amount)}` };
              }),
              allCost,
            ),
    };
  });
}

function totalOf(tokens: TokenTotals): number {
  return sum(TOKEN_KINDS.map(({ tokens: of }) => of(tokens)));
}

function sum(amounts: readonly number[]): number {
  return amounts.reduce((total, amount) => total + amount, 0);
}

function inProgressOf(part: Used, whole: Used): InProgress | null {
  const says = inProgressSays(part, whole);
  if (says === null) return null;
  return { says, amount: { cost: amountIn("cost", part), tokens: amountIn("tokens", part) } };
}

function inProgressSays(part: Used, whole: Used): string | null {
  if (isNothing(part)) return null;
  const isAll = microsOf(part.cost) === microsOf(whole.cost) && part.tokens === whole.tokens;
  return isAll ? "in progress" : `${usedSays(part)} in progress`;
}

/** What one step used, against the step that used most. */
export interface StepUsage {
  readonly node: string;
  readonly in_progress: string | null;
  /** A part for each time the run came to it. */
  readonly bar: Bar;
}

/**
 * What each step used, in the daemon's order. In dollars when any of them has a price, and then one
 * that has none says its tokens and has no length.
 */
export function byStep({
  usage: { steps },
  sessions,
}: Pick<RunView, "usage" | "sessions">): readonly StepUsage[] {
  const measure = steps.some(({ used }) => microsOf(used.cost) > 0) ? "cost" : "tokens";
  const of = Math.max(0, ...steps.map(({ used }) => amountIn(measure, used)));
  return steps.map(({ node, used, in_progress }) => {
    const says = usedSays(used);
    const whole = amountIn(measure, used);
    const visits = visitsOf(
      sessions.filter((session) => session.node === node),
      measure,
    );
    // A session that did not say what it used would make the bar shorter than its figure.
    const told = sum(visits.map(({ amount }) => amount)) === whole ? visits : [];
    // A visit with no price beside others that have one is heard, and has no length.
    const parts = told.filter(({ amount }) => amount > 0);
    const heard = told.length > 1 ? told.map((part) => within(part.says)) : [];
    return {
      node,
      in_progress: inProgressSays(in_progress, used),
      bar: {
        says,
        parts: parts.length > 0 ? parts : wholePart(whole, says),
        of,
        reader: [`${node} ${says}`, ...heard].join(", "),
      },
    };
  });
}

/** What each visit to a step used, by its `sessions`. */
function visitsOf(sessions: readonly SessionView[], measure: Measure): readonly BarPart[] {
  const measured = sessions.filter((session) => usedBy(session) !== null);
  const visits = [...new Set(measured.map(({ visit }) => visit))].sort((one, other) => one - other);
  return visits.map((visit) => {
    const ofIt = measured.filter((session) => session.visit === visit);
    const used = usedInAll(ofIt.flatMap((session) => usedBy(session) ?? []));
    const models = [...new Set(ofIt.map(({ model_name }) => model_name))];
    const who = [counted(ofIt.length, "session", "sessions"), listed(models)];
    return {
      kind: null,
      amount: amountIn(measure, used),
      says: [`Visit ${visit}`, usedSays(used), ...who].join(", "),
    };
  });
}

function usedInAll(each: readonly Used[]): Used {
  return {
    cost: dollarsOf(sum(each.map(({ cost }) => microsOf(cost)))),
    tokens: sum(each.map(({ tokens }) => tokens)),
    unpriced_tokens: sum(each.map(({ unpriced_tokens }) => unpriced_tokens ?? 0)),
  };
}

/** What `session` used, the turn under way included. `null` when nobody measured it. */
export function usedBy({ accounting }: SessionView): Used | null {
  return accounting?.meter ? usedOf(accounting.meter) : null;
}

// ---- The plans.

/** What is left of one window of a plan. */
export interface PlanWindow {
  /** Its provider and its ID. Two providers can have one name. */
  readonly key: string;
  readonly provider_name: string;
  readonly cli: KnownCli | null;
  readonly window: QuotaWindow;
  /** `84% used`. */
  readonly used: string;
  readonly level: MeterLevel;
  /** For who hears it: `Claude Code, Week, Fable, 84% used`. */
  readonly reader: string;
}

/**
 * The windows that limit a model `run` uses, the ones that are nearly used first. A provider that
 * says nothing of a plan has none.
 */
export function planWindows(
  { usage, sessions }: Pick<RunView, "usage" | "sessions">,
  { providers }: ProviderQuotasView,
  now: number,
): readonly PlanWindow[] {
  // A session that used nothing yet is no model of the usage.
  const models = [...usage.models, ...sessions];
  const windows = providers.flatMap(({ provider, provider_name, cli = null, windows }) => {
    const ofIt = models.filter((model) => model.provider === provider);
    return windows
      .filter((window) => holdsAt(window, now) && ofIt.some((model) => limits(window, model)))
      .map((window) => {
        const used = `${window.used_percent}% used`;
        return {
          key: `${provider}/${window.id}`,
          provider_name,
          cli,
          window,
          used,
          level: levelAt(window.used_percent),
          reader: `${provider_name}, ${window.name}, ${used}`,
        };
      });
  });
  return windows.toSorted(
    (one, other) => Number(one.level === "clear") - Number(other.level === "clear"),
  );
}

/** Whether a window still says something: it has not started again since it was read. */
function holdsAt({ resets_at }: QuotaWindow, now: number): boolean {
  return resets_at == null || resets_at > now;
}

/** Whether a window limits a model, by its family or by how its ID begins. */
function limits(
  { models: names = [] }: QuotaWindow,
  { cli = null, model }: { cli?: KnownCli | null | undefined; model?: string | null | undefined },
): boolean {
  if (names.length === 0) return true;
  // Nobody knows which model it is, so only what limits them all does.
  if (model == null) return false;
  const family = nameOf(cli, model).replace(/ \d+(\.\d+)*(?= |$)/, "");
  return names.some((name) => family === nameOf(cli, name) || model.startsWith(name));
}
