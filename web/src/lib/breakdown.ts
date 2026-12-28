// What a total is made of, and how a count reads. `crates/domain/src/breakdown.rs` is the twin that
// the other screens read.
//
// A screen says a total and writes only its exceptions beside it: `7 tools · ✕ 1 failed`. Whoever
// asks gets every part. The total is worked out from the parts and never kept beside them, so one
// that does not add up cannot be written.

import { MARK_WORDS, type Mark } from "../protocol/generated";
import { type Marked, markWord } from "./marks";
import { counted, grouped } from "./words";

/** How many of the things counted stand the same way. */
export interface BreakdownPart extends Marked {
  readonly count: number;
}

/** The parts of a total, in the order of the marks. What was not needed is no part of a total, so
 *  whoever counts leaves it out. */
export type Breakdown = readonly BreakdownPart[];

/** What is counted: one of them, and several. */
export type Noun = readonly [one: string, many: string];

export const TASKS: Noun = ["task", "tasks"];
export const CHECKS: Noun = ["check", "checks"];

const ORDER = Object.keys(MARK_WORDS) as Mark[];
/** The parts a screen writes beside the total. The rest says nothing that the total does not. */
const EXCEPTIONS: readonly Mark[] = ["failed_needs_you", "failed", "needs_you", "stopped"];

/** Counts one thing for each state. What failed is one part, which asks when any of it does: two
 *  parts with the same word and almost the same sign would read as a mistake. A part whose things
 *  have several words says the one that is true of all of them. */
export function breakdownOf(states: Iterable<Marked>): Breakdown {
  const parts = new Map<Mark, { mark: Mark; count: number; word: string }>();
  const all = [...states];
  const asks = all.some(({ mark }) => mark === "failed_needs_you");
  const ofAFailure: Mark = asks ? "failed_needs_you" : "failed";
  for (const state of all) {
    const mark = state.mark === "failed" ? ofAFailure : state.mark;
    const part = parts.get(mark);
    if (part) {
      part.count += 1;
      if (part.word !== state.word) part.word = markWord(mark, "unknown");
    } else {
      parts.set(mark, { mark, count: 1, word: state.word });
    }
  }
  return ORDER.flatMap((mark) => parts.get(mark) ?? []);
}

export function totalOf(counts: Breakdown): number {
  return counts.reduce((sum, { count }) => sum + count, 0);
}

export function doneOf(counts: Breakdown): number {
  return counts.find(({ mark }) => mark === "done")?.count ?? 0;
}

export function exceptionsOf(counts: Breakdown): Breakdown {
  return counts.filter(({ mark }) => EXCEPTIONS.includes(mark));
}

/** The part that failed, for the places that say no other one. */
export function failedOf(counts: Breakdown): Breakdown {
  return counts.filter(({ mark }) => MARK_WORDS[mark] === MARK_WORDS.failed);
}

/** What a count is made of, for who asks: a title over its parts. */
export interface CountCard {
  /** `Visited 4 times`, `3 tasks`. */
  readonly title: string;
  /** Each part with its words: `failed 3 times`, `1 failed`. */
  readonly parts: readonly { readonly mark: Mark; readonly said: string }[];
}

/** `3 tasks`, and each of its parts. */
export function cardOf(counts: Breakdown, noun: Noun): CountCard {
  return {
    title: counted(totalOf(counts), ...noun),
    parts: counts.map((part) => ({ mark: part.mark, said: partSays(part) })),
  };
}

/** A card in one sentence: `Visited 4 times: failed 3 times, then done`. */
export function sentenceOf({ title, parts }: CountCard): string {
  return parts.length > 0 ? `${title}: ${parts.map(({ said }) => said).join(", ")}` : title;
}

/** `3 failed`, `1 needs you`, `2 need you`. */
export function partSays({ count, word }: BreakdownPart): string {
  const says = count > 1 && word === MARK_WORDS.needs_you ? "need you" : word;
  return `${grouped(count)} ${says}`;
}

/** A total that fills up, for who reads words and sees no sign: `2 of 3 tasks done, 1 failed`.
 *  Without its noun where the title beside it has it: `2 of 3 done`. */
export function doneSays(counts: Breakdown, noun?: Noun): string {
  const total = totalOf(counts);
  const of = noun ? counted(total, ...noun) : grouped(total);
  return [`${grouped(doneOf(counts))} of ${of} done`, ...exceptionsOf(counts).map(partSays)].join(
    ", ",
  );
}

/** A total that stays open, for the same reader: `7 tools · 1 failed`. */
export function totalSays(counts: Breakdown, noun: Noun): string {
  return [counted(totalOf(counts), ...noun), ...exceptionsOf(counts).map(partSays)].join(" · ");
}
