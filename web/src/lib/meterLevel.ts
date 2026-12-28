import type { MeterLevel } from "../protocol/generated";

/** The share of a limit from which it is worth a warning. */
const NEARLY_USED = 80;
export const ALL_OF_IT = 100;

/** How close something is to being used up, from the percentage of it that is used. */
export function levelAt(percent: number): MeterLevel {
  if (percent >= ALL_OF_IT) return "reached";
  return percent >= NEARLY_USED ? "near" : "clear";
}
