// What a run may use, as New run offers it: the control beside the others, the two fields behind
// it, what the last runs of the workflow used, and the plans that are nearly used.
//
// A person writes a cost, a number of tokens, or both. What they write is held and sent as they
// wrote it, and the daemon reads it: an amount it refuses keeps its text and gets the daemon's
// words. A field they empty travels as `none`. A field they never wrote in says nothing, so what
// is configured holds, even where this screen does not know of it: the daemon tells nothing of a
// limit in dollars to who may not see prices, and a request that said there is none would lift it.
//
// Every amount here is the one the last report names, with who set it. Nothing on this side reads
// an amount or compares it with another limit.
//
// `crates/render/src/new_run/limit.rs` is its twin.

import {
  formatDollars,
  formatLimit,
  formatTokens,
  microsOf,
  writeDollars,
  writeTokens,
} from "../../lib/format";
import { counted } from "../../lib/words";
import type {
  ExecutionPlan,
  LimitOrigin,
  LowQuotaView,
  Measure,
  Meter,
  PastRunUsage,
  RunStatus,
  SpendLimit,
  Used,
  WrittenLimit,
} from "../../protocol/generated";
import { listed } from "../models/words";

/** Over the fields of the limit. */
export const LIMIT_FOR_THIS_RUN = "Limit for this run";
/**
 * Before when a plan that is nearly used starts again, by the clock of the screen: `It resets on
 * Friday at 18:00.`
 */
export const IT_RESETS = "It resets";
const EMPTY = "No limit";
/** What a request says for no limit. A blank is refused there. */
const NO_LIMIT = "none";
const START_ANYWAY = "You can start anyway, or pick another model.";

export const MEASURES = ["cost", "tokens"] as const satisfies readonly Measure[];

const LABELS: Record<Measure, string> = { cost: "Cost", tokens: "Tokens" };

/** Who set a limit, after `set`. `null` for the person who starts the run. */
const SET_BY: Record<LimitOrigin, string | null> = {
  workflow: "by the workflow",
  configuration: "in Settings",
  organization: "by your organization",
  person: null,
};

/**
 * What a person wrote as the limit of a workflow's runs. A measure they never wrote in is not here,
 * and one they emptied is blank.
 */
export type OwnLimit = Partial<Record<Measure, string>>;

/** What opens from the pill of the limit. */
export interface LimitPicker {
  readonly title: string;
  /** The cost, then the tokens. */
  readonly fields: ReadonlyArray<LimitField>;
  /** `null` while nobody said what they used, and when none used anything. */
  readonly past: PastRuns | null;
}

/** One measure of the limit, written into with a `Field` of its measure. */
export interface LimitField {
  readonly measure: Measure;
  readonly label: string;
  /**
   * As the person typed it, else the amount that is configured: `$25`, `40M`. Empty when there is
   * no limit.
   */
  readonly text: string;
  readonly placeholder: string;
  /** Who set what holds, when it was not the person: `Set by the workflow`. */
  readonly setBy: string | null;
  /** What is wrong with the amount, in the daemon's words. */
  readonly words: string | null;
}

/** What the last runs of the workflow used, on one line with the limit. */
export interface PastRuns {
  /** `What the last 3 runs of fragua cost. None of them finished yet.` */
  readonly says: string;
  /** From the one that used least to the one that used most. */
  readonly runs: ReadonlyArray<OnLine>;
  readonly limit: OnLine | null;
  /** What the whole line stands for: the largest of the amounts on it. */
  readonly of: number;
  /** All of it as sentences, for who hears it. */
  readonly reader: string;
}

/** An amount on the line of `PastRuns`, in millionths of a dollar or in tokens. */
export interface OnLine {
  readonly amount: number;
  /** `$3.15`, `4.10M tokens`. */
  readonly says: string;
}

/** The plans that may not have room for the run. They never hold the start back. */
export interface LowPlans {
  readonly plans: ReadonlyArray<LowPlan>;
  /**
   * What it means, once for all of them: `A run like the last one may not fit. You can start
   * anyway, or pick another model.`
   */
  readonly text: string;
}

export interface LowPlan {
  /** `84% of the week of Fable is used in Claude Code.` */
  readonly says: string;
  /** When it starts again, for the screen to say after `IT_RESETS` by its own clock. */
  readonly resetsAt: number | null;
}

/** What a person wrote as a request says it: one who empties a field wants no limit. */
export function asWritten(text: string): string {
  return text || NO_LIMIT;
}

/** The limit as a request says it. `null` for a person who wrote in no field. */
export function limitToAsk(own: OwnLimit): WrittenLimit | null {
  const written = MEASURES.flatMap((measure) => {
    const text = own[measure];
    return text === undefined ? [] : [[measure, asWritten(text)]];
  });
  return written.length > 0 ? Object.fromEntries(written) : null;
}

/** The amount of `limit` in `measure` as its field shows it: `$25`, `40M`. */
export function amountIn({ cost, tokens }: SpendLimit, measure: Measure): string | null {
  if (measure === "cost") {
    return cost == null ? null : writeDollars(microsOf(cost));
  }
  return tokens == null ? null : writeTokens(tokens);
}

/** What the control reads: `No limit`, `$25 limit`, `$25 or 40M tokens`. */
export function limitLabel(limit: SpendLimit): string {
  const says = formatLimit(limit);
  if (says === null) {
    return EMPTY;
  }
  return limit.cost != null && limit.tokens != null ? says : `${says} limit`;
}

/** What the control reads and who set it, for who hears it: `$25 limit, set by the workflow`. */
export function limitSpoken({ limit = {}, limit_from = {} }: ExecutionPlan): string {
  const isNone = MEASURES.every((measure) => limit[measure] == null);
  const setBy = MEASURES.flatMap((measure) => {
    const origin = isNone || limit[measure] != null ? limit_from[measure] : undefined;
    return (origin && SET_BY[origin]) ?? [];
  });
  const label = limitLabel(limit);
  return setBy.length > 0 ? `${label}, set ${listed([...new Set(setBy)])}` : label;
}

export function limitField(
  field: Pick<LimitField, "measure" | "text" | "setBy" | "words">,
): LimitField {
  return { ...field, label: LABELS[field.measure], placeholder: EMPTY };
}

/**
 * Who set what holds in `measure`, as `plan` says it. `isOwn` is for a field that shows what the
 * person wrote.
 */
export function limitSetBy(
  { limit = {}, limit_from = {} }: ExecutionPlan,
  measure: Measure,
  isOwn: boolean,
): string | null {
  const origin = limit_from[measure];
  if (!origin) {
    return null;
  }
  const allowed = formatLimit({ [measure]: limit[measure] });
  if (origin === "organization" && isOwn && allowed !== null) {
    // The line says what holds instead of what they wrote.
    return `Your organization allows ${allowed} at most.`;
  }
  const by = SET_BY[origin];
  return by && `Set ${by}`;
}

/**
 * The `runs` of `workflow` in the measure `limit` has. With a limit in both they are in dollars, and
 * so they are with none. Runs with no price have only their tokens.
 */
export function pastRuns(
  workflow: string,
  runs: ReadonlyArray<PastRunUsage>,
  limit: SpendLimit,
): PastRuns | null {
  const known = runs.flatMap(({ meter, status }) => {
    const used = meter && usedIn(meter);
    return used && (used.cost > 0 || used.tokens > 0)
      ? [{ used, status, isLeast: meter.at_least === true }]
      : [];
  });
  const isPriced = known.some(({ used }) => used.cost > 0);
  const measure = isPriced && (limit.cost != null || limit.tokens == null) ? "cost" : "tokens";
  const shown = known
    .map(({ used, isLeast }): OnLine => {
      const says = usedWords(measure, used);
      return { amount: used[measure], says: isLeast ? `at least ${says}` : says };
    })
    .toSorted((one, other) => one.amount - other.amount);
  const most = shown.at(-1);
  if (!most) {
    return null;
  }
  const allowed = formatLimit({ [measure]: limit[measure] });
  const mark: OnLine | null =
    allowed === null ? null : { amount: limitedTo(limit, measure), says: allowed };
  const going = known.filter(({ status }) => !FINAL.has(status)).length;
  const what = whatTheyAre(workflow, measure, known.length);
  const finished = notFinished(known.length, going);
  return {
    says: [`${what}.`, ...finished].join(" "),
    runs: shown,
    limit: mark,
    of: Math.max(most.amount, mark?.amount ?? 0),
    reader: [
      `${what}: ${listed(shown.map(({ says }) => says))}.`,
      ...finished,
      ...(mark ? [`The limit is ${mark.says}.`] : []),
    ].join(" "),
  };
}

/** The states a run does not leave, so it can use nothing more. */
const FINAL: ReadonlySet<RunStatus> = new Set(["finished", "closed"]);

/** What a run used, the cost in millionths of a dollar. */
interface Amounts extends Record<Measure, number> {
  readonly unpriced: number;
}

function usedIn({ spent, in_progress }: Meter): Amounts {
  const sum = (amount: (used: Used) => number) => amount(spent) + amount(in_progress);
  return {
    cost: sum(({ cost }) => microsOf(cost)),
    tokens: sum(({ tokens }) => tokens),
    unpriced: sum(({ unpriced_tokens = 0 }) => unpriced_tokens),
  };
}

/** `$3.15`, `$3.15 + 2.10M tokens` for a run some of whose tokens have no price, `4.10M tokens`. */
function usedWords(measure: Measure, { cost, tokens, unpriced }: Amounts): string {
  if (measure === "tokens") {
    return `${formatTokens(tokens)} tokens`;
  }
  const says = formatDollars(cost);
  return unpriced > 0 ? `${says} + ${formatTokens(unpriced)} tokens` : says;
}

function limitedTo({ cost, tokens }: SpendLimit, measure: Measure): number {
  return measure === "cost" ? microsOf(cost ?? "0") : (tokens ?? 0);
}

function whatTheyAre(workflow: string, measure: Measure, count: number): string {
  const which = count === 1 ? "last run" : `last ${counted(count, "run", "runs")}`;
  return `What the ${which} of ${workflow} ${measure === "cost" ? "cost" : "used"}`;
}

function notFinished(count: number, going: number): string[] {
  if (going === 0) {
    return [];
  }
  if (going === count) {
    return [count === 1 ? "It has not finished yet." : "None of them finished yet."];
  }
  return [
    going === 1 ? "One of them has not finished yet." : `${going} of them have not finished yet.`,
  ];
}

/** The plans of `low` that are nearly used at `now`. `ran` says whether the workflow ran before. */
export function lowPlans(
  low: ReadonlyArray<LowQuotaView>,
  now: number,
  ran: boolean,
): LowPlans | null {
  const plans = low
    .filter(({ window }) => window.resets_at == null || window.resets_at > now)
    .map(lowPlan);
  const which = ran ? "A run like the last one" : "This run";
  return plans.length > 0 ? { plans, text: `${which} may not fit. ${START_ANYWAY}` } : null;
}

function lowPlan({ window, provider_name }: LowQuotaView): LowPlan {
  // A window of some models names them after what it lasts: `Week, Fable`.
  const [lasts = "", ...models] = window.name.split(", ");
  const of = models.length > 0 ? ` of ${models.join(", ")}` : "";
  return {
    says: `${window.used_percent}% of the ${lasts.toLowerCase()}${of} is used in ${provider_name}.`,
    resetsAt: window.resets_at ?? null,
  };
}
