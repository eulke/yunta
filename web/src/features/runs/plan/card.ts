// What the painters of a plan's card share: how its parts are named on the page, and which card it is.

import { createContext, useContext } from "react";
import { partKey } from "../../../lib/format";
import type {
  Part,
  PlanBlock,
  PlanBlockBody,
  PlanCard,
  PlanPlace,
  Share,
  StepRef,
  StepRow,
  ThreadEntryBody,
} from "../../../protocol/generated";

export type PlanEntry = Extract<ThreadEntryBody, { kind: "plan" }>;
export type CardStep = Extract<StepRow, { kind: "step" }>;
export type CardPerson = Extract<StepRow, { kind: "person" }>;

/** The words every screen puts beside the ones of the daemon. */
export const SIGNS = {
  changed: "changed",
  worse: "worse",
  unprotected: "leaves a risk",
  /** What a link says once its note is in the box, for a second press to take it out. */
  in_the_box: "In your note",
} as const;

/** Every line about a step of the plan, in the order the card has them. */
export function stepsOf(blocks: readonly PlanBlock[]): readonly CardStep[] {
  return blocks.flatMap(({ body }) => {
    const drawing = body.kind === "picture" ? body.painted : null;
    const view = body.kind === "steps" ? body : drawing?.kind === "calendar" ? drawing : null;
    return view?.rows.filter((row) => row.kind === "step") ?? [];
  });
}

/** Whether a later round took the place of the plan of `card`. */
export function isReplaced(card: PlanCard): boolean {
  return typeof card.replaced_by === "number";
}

// ---- Its places, for the decision that shows it.

/** The place a decision names for each kind of block a person has read once it is in front of them. */
const READ_IN_PLACE: { readonly [kind in PlanBlockBody["kind"]]?: Part["kind"] } = {
  choices: "choices",
  limits: "left_out",
  risks: "risks",
};

/** The place of a decision that a block says, for the kinds that are read where they stand. */
export function placeReadIn({ body }: PlanBlock): Part["kind"] | null {
  return READ_IN_PLACE[body.kind] ?? null;
}

/** The block that says `place` of a decision. `null` for a place that is no block. */
export function blockOfPlace(blocks: readonly PlanBlock[], place: string): string | null {
  return blocks.find((block) => placeReadIn(block) === place)?.id ?? null;
}

// ---- Which card it is.

const VERSIONS = new WeakMap<PlanCard, number>();
let versions = 0;

/**
 * Names what a card says for who reads the plan beside it: the window keeps the card it has while
 * nothing in it changes, so another one says something else.
 */
export function versionOf(card: PlanCard): number {
  const known = VERSIONS.get(card);
  if (known !== undefined) return known;
  versions += 1;
  VERSIONS.set(card, versions);
  return versions;
}

/** The whole of a line, in the ten-thousandths a `Share` counts. */
export const WHOLE = 10_000;

/** `share` of a whole, as CSS and SVG write it. */
export function percent(share: Share): string {
  return `${share / 100}%`;
}

// ---- What is where on the page.

/** The card a painter is in. */
interface CardOnScreen {
  /** The entry of the thread that shows it: two rounds of a plan stand on one page. */
  readonly entry: string;
  /** The plan it is of, which a note on it names. */
  readonly document: string;
}

export const CardOnScreenContext = createContext<CardOnScreen | null>(null);

export function useCardOnScreen(): CardOnScreen {
  const card = useContext(CardOnScreenContext);
  if (!card) throw new Error("a part of a plan's card is outside of it");
  return card;
}

/** The id of the element of a block. */
export function blockId(entry: string, block: string): string {
  return `${entry}/block:${block}`;
}

/** The id of its heading, which names the drawing or the table under it. */
export function headingId(entry: string, block: string): string {
  return `${blockId(entry, block)}/heading`;
}

/** Names a place inside its block, for a link to find it. */
export function placeKey({ part, passage }: PlanPlace): string {
  return passage ? `${partKey(part)}@${passage.start}` : partKey(part);
}

/** What an element is about, for the step under the pointer to light everywhere at once. */
export function aboutSteps(steps: readonly StepRef[]): string | undefined {
  return steps.length > 0 ? steps.map(({ id }) => id).join(" ") : undefined;
}

/** The part of the card a link leads to: a block, or a row of it. */
export function partOnScreen(
  entry: string,
  block: string,
  place: PlanPlace | null,
): HTMLElement | null {
  const found = document.getElementById(blockId(entry, block));
  if (!found || !place) return found;
  const key = placeKey(place);
  const rows = found.querySelectorAll<HTMLElement>("[data-place]");
  return [...rows].find((row) => row.dataset.place === key) ?? found;
}

declare module "react" {
  interface CSSProperties {
    /** How many columns a drawing has, which its styles count with. */
    [name: `--${string}`]: number;
  }
}
