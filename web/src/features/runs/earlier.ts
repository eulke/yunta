// What a row says of the visits before it: the sentence that opens the rows it holds, and each of
// them in one line. No line has a sign, because one for each would repeat the same drawing down the
// list. `crates/render/src/run_window/earlier.rs` is the twin that the other screens read.

import { sentenceOf } from "../../lib/breakdown";
import { type Marked, marked } from "../../lib/marks";
import { ordinal, visited } from "../../lib/visits";
import { counted } from "../../lib/words";
import type { ThreadEntryBody } from "../../protocol/generated";
import { markedVisit } from "./runView";
import { failureSays } from "./runWindow";

type StepBody = Extract<ThreadEntryBody, { kind: "step" }>;
type ChecksBody = Extract<ThreadEntryBody, { kind: "checks" }>;
/** A row of the thread that is one visit, and may hold the ones before it. */
export type VisitBody = StepBody | ChecksBody;

export function isVisit(body: ThreadEntryBody): body is VisitBody {
  return body.kind === "step" || body.kind === "checks";
}

/** How the visit of a row stands. Everybody reads the same rows, so one that waits does not say who
 *  must answer. */
export function stands(row: VisitBody): Marked {
  return row.kind === "step"
    ? markedVisit(row, "unknown")
    : marked("ChecksState", row.state, "unknown");
}

/**
 * `Visited 4 times: failed 3 times, then done`, which opens the rows inside `row`. Of a step that
 * the run did not have to come back to it says only how many visits there were. `null` for a row
 * with no visits to say and nothing to open.
 */
export function visitsSay(row: VisitBody): string | null {
  if (row.sign) return sentenceOf(row.sign);
  if (!row.inside?.length) return null;
  const { mark } = stands(row);
  return visited(row.visit, mark === "running" || mark === "needs_you");
}

/** A row inside another one, in the parts that line up down the list. */
export interface EarlierRow {
  /** `2nd`, of an earlier visit to what the other row is about. Empty for what ran in between. */
  readonly nth: string;
  /** `failed`, or the name of the step that ran in between. Empty for what only happened. */
  readonly says: string;
  /** The last line that it printed, or what came of it. */
  readonly came: string;
}

/** `held`, which is inside `holder`. */
export function earlierRow(held: ThreadEntryBody, holder: VisitBody): EarlierRow {
  if (held.kind === "fact") return { nth: "", says: "", came: held.text };
  if (!isVisit(held)) return { nth: "", says: "", came: "" };
  const { mark, word } = stands(held);
  const came = held.kind === "step" ? (lastLine(held.output) ?? held.summary) : checksCame(held);
  if (areAboutTheSame(held, holder)) return { nth: ordinal(held.visit), says: word, came };
  return { nth: "", says: mark === "done" ? held.label : `${held.label} ${word}`, came };
}

function areAboutTheSame(one: VisitBody, other: VisitBody): boolean {
  if (one.kind === "checks" || other.kind === "checks") return one.kind === other.kind;
  return one.node === other.node && one.label === other.label;
}

/** What the only check printed, or the names of the ones that failed out of several. */
function checksCame({ passed, failures }: ChecksBody): string {
  const [first] = failures;
  if (!first) return counted(passed, "check", "checks");
  if (failures.length === 1 && passed === 0) return lastLine(first.output) ?? failureSays(first);
  return failures.map(({ name }) => name).join(", ");
}

function lastLine(printed: string | null | undefined): string | null {
  const lines = (printed ?? "").split("\n").map((line) => line.trim());
  return lines.findLast((line) => line !== "") ?? null;
}
