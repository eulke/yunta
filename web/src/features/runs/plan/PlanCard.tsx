import { ChevronDown } from "lucide-react";
import { type RefObject, useMemo, useRef } from "react";
import type { PlanBlock, PlanBlockBody, ThreadEntry } from "../../../protocol/generated";
import { useRunScreen } from "../runScreen";
import { Block } from "./Block";
import { CardOnScreenContext, isReplaced, type PlanEntry } from "./card";
import { PlanIndex } from "./PlanIndex";
import { useKeptFocus } from "./useKeptFocus";
import { useLitSteps, usePlacesAtHand } from "./usePointing";
import { useReadParts } from "./useReadParts";
import "./plan.css";

/**
 * A plan as its card says it: a part under another, in the order they come. The words, the order and
 * every place of a drawing are the daemon's. A round that another one replaced is a line, until
 * somebody opens it.
 */
export function PlanCard({
  entry,
  plan,
  isOpen,
}: {
  entry: ThreadEntry;
  plan: PlanEntry;
  /** Somebody opened a round that another one replaced, or reads there. */
  isOpen: boolean;
}) {
  const { card, document } = plan;
  const folds = isReplaced(card);
  const isLine = folds && !isOpen;
  const { fold } = useRunScreen();
  const element = useRef<HTMLElement>(null);
  const on = useMemo(() => ({ entry: entry.id, document }), [entry.id, document]);
  const { title, says, blocks } = card;
  // The opening ends with the facts, and with what to look at first when there is some.
  const opening = blocks.findLastIndex((block) => ENDS_THE_OPENING.has(block.body.kind));
  const toggle = () => element.current && fold(entry.id, element.current, isLine);
  return (
    // The same element open and closed, for it to stay under the hand that folds it.
    <section
      ref={element}
      className="plan-card"
      data-line={isLine}
      aria-label={isLine ? undefined : title}
    >
      <header data-covers>
        {folds ? (
          <h2>
            <button type="button" aria-expanded={!isLine} onClick={toggle}>
              {title}
              {says ? <span> · {says}</span> : null}
              <ChevronDown aria-hidden className="run-chevron" />
            </button>
          </h2>
        ) : (
          <>
            <h2>{title}</h2>
            {says ? <span>{says}</span> : null}
          </>
        )}
        {isLine ? null : <PlanIndex entry={entry.id} title={title} blocks={blocks} />}
      </header>
      {isLine ? null : (
        <CardOnScreenContext value={on}>
          <Pointing card={element} />
          {folds ? null : <Reading card={element} blocks={blocks} />}
          {blocks.map((block, at) => (
            <Block key={block.id} block={block} opens={at <= opening} />
          ))}
        </CardOnScreenContext>
      )}
    </section>
  );
}

const ENDS_THE_OPENING: ReadonlySet<PlanBlockBody["kind"]> = new Set(["facts", "first"]);

/** Apart from the card, so that what the reader has in sight paints none of its parts. */
function Reading({
  card,
  blocks,
}: {
  card: RefObject<HTMLElement | null>;
  blocks: readonly PlanBlock[];
}) {
  useReadParts(card, blocks);
  return null;
}

/** Apart from the card, so that what opens beside it paints none of its parts. */
function Pointing({ card }: { card: RefObject<HTMLElement | null> }) {
  useLitSteps(card);
  usePlacesAtHand(card);
  useKeptFocus(card);
  return null;
}
