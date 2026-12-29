// What a recorded text says and what the page says, put in the same form for the suites that compare
// them word by word.

import { doneOf, exceptionsOf, partSays, STEPS, totalOf } from "../../../lib/breakdown";
import type { PlanCard, RunView } from "../../../protocol/generated";
import { builtSoFar } from "../runView";

/** The fields a painter goes by, whole. No other one holds back a text from who reads. */
const NOT_FOR_READING: ReadonlySet<string> = new Set([
  // Which painter a value is for.
  "kind",
  // Names of blocks and of places, for links and notes.
  "id",
  "block",
  "place",
  "to",
  // How a step goes, which its line says in words.
  "state",
]);

/** The words that say how something is drawn. The ones beside them say the same to who reads. */
const LOOKS: ReadonlySet<string> = new Set([
  "anchor",
  "is",
  "mark",
  "shade",
  "stands",
  "touch",
  "undo",
  // The picture itself: its `says` tells it.
  "svg",
]);

/** The fields whose numbers are read, and not measured. */
const NUMBERS: ReadonlySet<string> = new Set(["number"]);

/** What a recorded `value` has to say, wherever it is inside it. */
export function textsIn(value: unknown, field = ""): string[] {
  if (NOT_FOR_READING.has(field)) return [];
  if (typeof value === "string") {
    if (LOOKS.has(field)) return [];
    // Each line stands by itself: a paragraph of its own, or a row of code after its number.
    return value.split("\n").map(plain);
  }
  if (typeof value === "number") return NUMBERS.has(field) ? [String(value)] : [];
  if (Array.isArray(value)) return value.flatMap((one) => textsIn(one, field));
  if (value === null || typeof value !== "object") return [];
  return Object.entries(value).flatMap(([name, one]) => textsIn(one, name));
}

/** What the header of `card` says after its title: how many of its steps are done while somebody
 *  builds them, with the numbers painted beside it, and otherwise the words of the card. */
export function saidByTheTitle(card: PlanCard, run: RunView | null = null): string {
  const built = builtSoFar(run, card);
  if (!built) return card.says ?? "";
  const rest = built.filter(({ mark }) => mark !== "done").map((part) => `, ${partSays(part)}`);
  const steps = STEPS[totalOf(built) === 1 ? 0 : 1];
  const painted = exceptionsOf(built).map(({ count }) => count);
  return `${doneOf(built)}/${totalOf(built)} ${steps} done${rest.join("")}${painted.join("")}`;
}

/** A text without the marks of its code, which the page paints and does not show. */
export function plain(text: string): string {
  return text
    .replace(/`([^`\n]+)`/g, "$1")
    .replace(/\s+/g, " ")
    .trim();
}

/** What `element` says to who sees it and to who hears it. */
export function readOf(element: Element): string {
  const named = ["aria-label", "alt", "title"];
  const names = [element, ...element.querySelectorAll("*")].flatMap((one) =>
    named.flatMap((name) => one.getAttribute(name) ?? []),
  );
  return [element.textContent ?? "", ...names].map(plain).join("\n");
}
