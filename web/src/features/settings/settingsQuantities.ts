import { type AmountKind, isAmount, writeAmount } from "../../lib/amounts";
import type { ConfigQuantity, FieldRules } from "../../protocol/generated";

/** What is written as a whole number and a unit. */
export type MeasuredKind = Exclude<ConfigQuantity, AmountKind>;

export function integerError(raw: string, rules?: FieldRules | null) {
  const min = rules?.min ?? 0;
  const max = Math.min(rules?.max ?? Number.MAX_SAFE_INTEGER, Number.MAX_SAFE_INTEGER);
  if (!/^\d+$/.test(raw)) return "Enter a whole number using digits only.";
  if (Number(raw) < min) return `Enter at least ${min}.`;
  if (Number(raw) > max) return `Enter a whole number up to ${max.toLocaleString()}.`;
  return undefined;
}

export const units: Record<MeasuredKind, Record<string, number>> = {
  duration: { s: 1, m: 60, h: 3600, d: 86400 },
  bytes: { B: 1, KiB: 1024, MiB: 1024 ** 2, GiB: 1024 ** 3 },
};

export function splitQuantity(raw: string, kind: MeasuredKind) {
  const match = /^(\d+)\s*([a-zA-Z]*)$/.exec(raw.trim());
  const unit = match?.[2] || (kind === "bytes" ? "B" : "");
  return match?.[1] && Object.hasOwn(units[kind], unit) ? { amount: match[1], unit } : undefined;
}

// Compare familiar spellings only. The daemon parses the full advanced syntax.
export function magnitude(raw: string, kind: MeasuredKind) {
  if (kind === "bytes") {
    const size = splitQuantity(raw, kind);
    const factor = size && units.bytes[size.unit];
    return size && factor ? BigInt(size.amount) * BigInt(factor) : undefined;
  }
  const parts = raw
    .trim()
    .matchAll(/(\d+)\s*(s(?:econds?|ecs?)?|m(?:inutes?|ins?)?|h(?:ours?|rs?)?|d(?:ays?)?)\s*/gi);
  let seconds = 0n;
  let cursor = 0;
  for (const match of parts) {
    const [, value, unit] = match;
    if (match.index !== cursor || !unit || unit === "M" || !value) return undefined;
    const scale = units.duration[unit.toLowerCase().charAt(0)];
    if (!scale) return undefined;
    seconds += BigInt(value) * BigInt(scale);
    cursor += match[0].length;
  }
  return cursor > 0 && cursor === raw.trim().length ? seconds : undefined;
}

export function formatQuantity(raw: string, kind: ConfigQuantity) {
  if (isAmount(kind)) return writeAmount(raw, kind);
  const amount = magnitude(raw, kind);
  if (amount === undefined) return raw;
  const [unit, factor] = Object.entries(units[kind])
    .reverse()
    .find(([, factor]) => amount > 0n && amount % BigInt(factor) === 0n) ?? [
    kind === "bytes" ? "B" : "s",
    1,
  ];
  return `${amount / BigInt(factor)} ${unit}`;
}
