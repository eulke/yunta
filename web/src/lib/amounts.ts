// The dollars and the tokens a person writes in a field, read as the configuration reads them. The
// daemon has the last word on each one: this says what is wrong while the person still writes.

import type { ConfigQuantity } from "../protocol/generated";
import { writeDollars, writeTokens } from "./format";

/** What an amount counts. It is written whole, and never with a unit apart. */
export type AmountKind = Extract<ConfigQuantity, "money" | "tokens">;

export function isAmount(kind: ConfigQuantity | null | undefined): kind is AmountKind {
  return kind === "money" || kind === "tokens";
}

const WHOLE = "(\\d+|\\d{1,3}(?:,\\d{3})+)";
const DOLLARS = new RegExp(`^\\$?\\s*${WHOLE}(?:\\.(\\d+))?$`);
const TOKENS = new RegExp(`^${WHOLE}(?:\\.(\\d+))?\\s*([kmb])?$`, "i");
/** The zeros of a unit of tokens, which are also the decimals an amount in it can have. */
const ZEROS: Record<string, number> = { k: 3, m: 6, b: 9 };
/** An amount of dollars counts millionths. */
const ZEROS_OF_A_DOLLAR = 6;

/** Millionths of a dollar, or tokens. `undefined` for a text that is neither. */
export function amountOf(raw: string, kind: AmountKind): number | undefined {
  const [, whole, decimals = "", unit = ""] =
    (kind === "money" ? DOLLARS : TOKENS).exec(raw.trim()) ?? [];
  if (whole === undefined) return undefined;
  const zeros = kind === "money" ? ZEROS_OF_A_DOLLAR : (ZEROS[unit.toLowerCase()] ?? 0);
  if (decimals.length > zeros) return undefined;
  const amount = Number(whole.replaceAll(",", "") + decimals.padEnd(zeros, "0"));
  return Number.isSafeInteger(amount) ? amount : undefined;
}

/** What is wrong with an amount a person wrote. `undefined` for one that can be read. */
export function amountError(raw: string, kind: AmountKind, takesZero = false): string | undefined {
  const amount = amountOf(raw, kind);
  if (amount === undefined)
    return kind === "money"
      ? "Write dollars, such as 25 or 0.50."
      : "Write tokens, such as 40M or 600,000.";
  if (amount === 0 && !takesZero) return "Write more than zero, or leave it empty.";
  return undefined;
}

/** An amount in the one way the whole product writes it. A text that cannot be read stays as it is. */
export function writeAmount(raw: string, kind: AmountKind): string {
  const amount = amountOf(raw, kind);
  if (amount === undefined) return raw;
  return kind === "money" ? writeDollars(amount) : writeTokens(amount);
}
