// What something used the last times it ran, one dot for each, beside the limit a person writes for
// it: whether a limit is reasonable shows at a glance.

import { listed } from "../features/models/words";
import { type AmountKind, amountOf } from "../lib/amounts";
import { formatDollars, formatTokens, microsOf, writeDollars, writeTokens } from "../lib/format";
import type { Meter } from "../protocol/generated";
import "./PastUsage.css";

const READS: Record<AmountKind, (amount: number) => string> = {
  money: formatDollars,
  tokens: (count) => `${formatTokens(count)} tokens`,
};
const WRITES: Record<AmountKind, (amount: number) => string> = {
  money: writeDollars,
  tokens: (count) => `${writeTokens(count)} tokens`,
};
/** What stands past the last thing drawn, so a mark at the end has room for its name. */
const ROOM = 1.1;
/** The part of the axis under which two dots are too close for a label each. */
const APART = 0.25;
/** As many amounts as their labels fit under the axis. Of more, it names the two ends. */
const NAMED = 3;

interface OnAxis {
  readonly amount: number;
  readonly says: string;
}

function usedIn(kind: AmountKind, { spent, in_progress }: Meter): number {
  return kind === "money"
    ? microsOf(spent.cost) + microsOf(in_progress.cost)
    : spent.tokens + in_progress.tokens;
}

/** In dollars, and in tokens too when that is what a limit counts or all that is known. */
export function PastUsage({
  of: name,
  meters,
  limit,
}: {
  /** What ran: `sort`, `this workflow`. */
  of: string;
  meters: readonly (Meter | null | undefined)[];
  /** The limit as a person writes it. */
  limit: Partial<Record<AmountKind, string>>;
}) {
  const known = meters.filter((meter) => meter != null);
  const has = (kind: AmountKind) => known.some((meter) => usedIn(kind, meter) > 0);
  const kinds: AmountKind[] = has("money")
    ? limit.tokens
      ? ["money", "tokens"]
      : ["money"]
    : has("tokens")
      ? ["tokens"]
      : [];
  return kinds.map((kind) => (
    <Strip
      key={kind}
      kind={kind}
      name={name}
      amounts={known.map((meter) => usedIn(kind, meter))}
      limit={amountOf(limit[kind] ?? "", kind) ?? 0}
    />
  ));
}

function Strip({
  kind,
  name,
  amounts,
  limit,
}: {
  kind: AmountKind;
  name: string;
  amounts: readonly number[];
  limit: number;
}) {
  const reads = READS[kind];
  const runs = amounts
    .toSorted((one, other) => one - other)
    .map((amount): OnAxis => ({ amount, says: reads(amount) }));
  const mark: OnAxis | null = limit > 0 ? { amount: limit, says: WRITES[kind](limit) } : null;
  const verb = kind === "money" ? "cost" : "used";
  const times = amounts.length === 1 ? "the last time" : `the last ${amounts.length} times`;
  return (
    <figure className="past-usage">
      <PastLine
        runs={runs}
        limit={mark}
        reader={`${range(runs)}${mark ? `, and the limit is ${mark.says}` : ""}`}
      />
      <figcaption>
        What <b>{name}</b> {verb} {times}.
      </figcaption>
    </figure>
  );
}

/** The axis alone: a dot for each amount and a mark at the limit, all at one scale. */
export function PastLine({
  runs,
  limit,
  reader,
}: {
  /** From the one that used least to the one that used most. */
  runs: readonly OnAxis[];
  limit: OnAxis | null;
  /** All of it, for who hears it. */
  reader: string;
}) {
  const end = Math.max(runs.at(-1)?.amount ?? 0, limit?.amount ?? 0) * ROOM;
  const at = (amount: number) => `${((100 * amount) / end).toFixed(2)}%`;
  return (
    <div role="img" aria-label={reader} className="past-axis">
      {runs.map(({ amount, says }, index) => (
        <i
          // biome-ignore lint/suspicious/noArrayIndexKey: two of them can have used the same.
          key={index}
          style={{ left: at(amount) }}
          title={says}
        />
      ))}
      {limit ? (
        <span className="past-limit" style={{ left: at(limit.amount) }} title={limit.says}>
          <span>Limit</span>
        </span>
      ) : null}
      {labelled(runs, end).map(({ amount, says }) => (
        <span key={amount} className="past-label" style={{ left: under(at(amount), says) }}>
          {says}
        </span>
      ))}
    </div>
  );
}

/** Centered at `at`, and never out of the axis. */
function under(at: string, says: string): string {
  const half = `${says.length / 2}ch`;
  return `clamp(${half}, ${at}, calc(100% - ${half}))`;
}

/**
 * What stands under the axis: each amount when there are few, one label for those too close to have
 * their own, and of many the least and the most.
 */
function labelled(runs: readonly OnAxis[], end: number): OnAxis[] {
  const isApart = (one: OnAxis, other: OnAxis) => (other.amount - one.amount) / end > APART;
  if (runs.length > NAMED) {
    const [least, most] = [runs[0], runs.at(-1)];
    if (!least || !most) return [];
    return isApart(least, most) ? [least, most] : [{ amount: most.amount, says: range(runs) }];
  }
  const groups: OnAxis[][] = [];
  for (const run of runs) {
    const last = groups.at(-1);
    const before = last?.at(-1);
    if (last && before && !isApart(before, run)) last.push(run);
    else groups.push([run]);
  }
  return groups.map((group) => ({
    amount: ((group[0]?.amount ?? 0) + (group.at(-1)?.amount ?? 0)) / 2,
    says: listed(withOneUnit(group)),
  }));
}

function range(runs: readonly OnAxis[]): string {
  const ends = [runs[0], runs.at(-1)].flatMap((run) => run ?? []);
  return [...new Set(ends.map(({ says }) => says))].join(" to ");
}

const UNIT = / tokens$/;

function withOneUnit(runs: readonly OnAxis[]): string[] {
  return runs.map(({ says }, index) => (index < runs.length - 1 ? says.replace(UNIT, "") : says));
}
