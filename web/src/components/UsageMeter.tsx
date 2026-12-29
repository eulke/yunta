// What was used of a limit, as every screen draws it. The daemon says it all: the words, the level
// and the length of each part. A screen picks a size, and never a threshold, a rounding or a phrase.

import { OctagonAlert, TriangleAlert } from "lucide-react";
import type { ComponentProps } from "react";
import type { Meter, MeterLevel } from "../protocol/generated";
import "./UsageMeter.css";

/**
 * `cell` puts the amount over a thin bar, for a list. `line` puts both in one row, for a control or
 * a header. `block` is the whole meter, with what is left at its end beside the sign of its level.
 */
type MeterSize = "cell" | "line" | "block";

/** The parts of a bar, the surest first. An `expected` one is an estimate and nobody used it. */
export type BarPart = "spent" | "in_progress" | "reserved" | "expected";

interface UsageMeterProps {
  of: Meter | null | undefined;
  size?: MeterSize;
  /** What it measures, for who hears it: `Used`, `Used today`. */
  name?: string;
  /** What may still be used, in the unit of the bar. */
  expected?: number;
}

interface UsageBarProps extends UsageMeterProps {
  /** Where the limit was before it rose, in the unit of the bar. */
  was?: number | null | undefined;
}

/** A meter with its words. Nothing at all without a meter, and no bar without a limit to draw. */
export function UsageMeter({
  of: meter,
  size = "cell",
  name = "Used",
  expected = 0,
}: UsageMeterProps) {
  if (!meter) return null;
  const { level } = meter;
  const left = size === "block" ? meter.left : null;
  const amount = (
    <span className="usage-words" aria-hidden="true">
      {left ? null : <LevelMark level={level} />}
      <MeterAmount of={meter} />
      {left ? (
        <span className="usage-left" data-level={level}>
          <LevelMark level={level} />
          {left}
        </span>
      ) : null}
    </span>
  );
  return (
    <span
      className="usage-meter"
      data-size={size}
      title={size === "block" ? undefined : meter.reader}
    >
      {amount}
      {meter.bar ? (
        <UsageBar of={meter} size={size} name={name} expected={expected} />
      ) : (
        <span className="sr-only">
          {name} {meter.reader}
        </span>
      )}
    </span>
  );
}

/** The bar of a meter alone, for a place whose own sentence says the amounts. */
export function UsageBar({
  of: meter,
  size = "cell",
  name = "Used",
  expected = 0,
  was,
}: UsageBarProps) {
  if (!meter?.bar) return null;
  const { spent, in_progress, reserved, limit } = meter.bar;
  return (
    <LimitBar
      parts={{ spent, in_progress, reserved, expected }}
      limit={limit}
      was={was}
      level={meter.level}
      size={size}
      role="meter"
      aria-label={name}
      aria-valuemin={0}
      aria-valuemax={limit}
      aria-valuenow={Math.min(spent + in_progress, limit)}
      aria-valuetext={meter.reader}
    />
  );
}

interface LimitBarProps extends ComponentProps<"span"> {
  parts: Partial<Record<BarPart, number>>;
  limit: number;
  /** Where the limit was before it rose. */
  was?: number | null | undefined;
  level?: MeterLevel;
  size?: MeterSize;
  /** Whether the parts are what the end of the limit keeps, and not what its start used. */
  fromEnd?: boolean;
}

const PARTS: readonly BarPart[] = ["spent", "in_progress", "reserved", "expected"];

/**
 * Parts in proportion to a limit. Once they pass it, the whole bar is what they add up to and a mark
 * stands where the limit is, as one does where it was before it rose. Not a meter by itself: who
 * draws it says what it is.
 */
export function LimitBar({
  parts,
  limit,
  was = null,
  level = "clear",
  size = "cell",
  fromEnd = false,
  ...rest
}: LimitBarProps) {
  const drawn = PARTS.map((part) => ({ part, amount: parts[part] ?? 0 })).filter(
    ({ amount }) => amount > 0,
  );
  const total = drawn.reduce((sum, { amount }) => sum + amount, 0);
  const scale = Math.max(limit, total);
  const share = (amount: number) => `${((100 * amount) / scale).toFixed(2)}%`;
  return (
    <span
      className="usage-bar"
      data-size={size}
      data-level={level}
      data-from-end={fromEnd}
      {...rest}
    >
      {drawn.map(({ part, amount }) => (
        <span key={part} data-part={part} style={{ flexBasis: share(amount) }} />
      ))}
      {total < scale ? <span data-part="left" /> : null}
      {scale > limit ? <span data-part="limit" style={{ left: share(limit) }} /> : null}
      {was === null ? null : <span data-part="was" style={{ left: share(was) }} />}
    </span>
  );
}

/** The sign that goes with the color of a level. None while a limit is far. */
export function LevelMark({ level }: { level: MeterLevel }) {
  if (level === "clear") return null;
  const Icon = level === "near" ? TriangleAlert : OctagonAlert;
  return <Icon className="usage-mark" data-level={level} aria-hidden="true" />;
}

/** `$22.31 of $25`, the figure first and what surrounds it with less weight. */
export function MeterAmount({
  of: { amount, aside },
  compact = false,
}: {
  of: Pick<Meter, "amount" | "aside">;
  compact?: boolean;
}) {
  const [, before = "", figure = amount, after = ""] =
    /^(at least )?(.+?)( of .+)?$/.exec(amount) ?? [];
  return (
    <span className="usage-amounts">
      <span className="usage-amount">
        {before}
        <b>{figure}</b>
        {compact ? after.replace(/^ of (?=[$\d])/, " / ") : after}
      </span>
      {aside ? (
        <>
          {" "}
          <span className="usage-amount">{aside}</span>
        </>
      ) : null}
    </span>
  );
}
