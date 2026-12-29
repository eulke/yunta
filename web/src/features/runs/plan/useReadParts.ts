import { type RefObject, useEffect, useState } from "react";
import type { Part, PlanBlock } from "../../../protocol/generated";
import { useRunScreen } from "../runScreen";
import { useOfWindow } from "../useLiveRun";
import { blockId, placeReadIn, useCardOnScreen } from "./card";

/** How much of a block has to be in sight for its reader to have it in front of them. */
const IN_SIGHT = 0.1;

/**
 * Tells the run which places of its decision the reader had in front of them on the card, as the
 * ones that open beside it do. The card can be read before the decision is.
 */
export function useReadParts(
  card: RefObject<HTMLElement | null>,
  blocks: readonly PlanBlock[],
): void {
  const { live } = useRunScreen();
  const { entry, document: plan } = useCardOnScreen();
  const [read, setRead] = useState<ReadonlySet<Part["kind"]>>(new Set());
  const places = blocks.flatMap((block) => {
    const kind = placeReadIn(block);
    return kind ? [[blockId(entry, block.id), kind] as const] : [];
  });
  const named = JSON.stringify(places);
  useEffect(() => {
    const at = new Map(JSON.parse(named) as typeof places);
    const pane = card.current?.closest(".run-scroll");
    if (!pane) return;
    const sight = new IntersectionObserver(
      (seen) => {
        const kinds = seen.flatMap(({ isIntersecting, target }) => {
          const kind = isIntersecting ? at.get(target.id) : undefined;
          return kind ? [kind] : [];
        });
        if (kinds.length > 0) setRead((before) => new Set([...before, ...kinds]));
      },
      { root: pane, threshold: IN_SIGHT },
    );
    for (const id of at.keys()) {
      const block = document.getElementById(id);
      if (block) sight.observe(block);
    }
    return () => sight.disconnect();
  }, [card, named]);

  const decisions = useOfWindow(live, (model) =>
    (model.run?.decisions ?? []).map(({ id }) => model.places(id).length).join(),
  );
  // biome-ignore lint/correctness/useExhaustiveDependencies: another decision read marks them again
  useEffect(() => {
    for (const kind of read) live.act({ kind: "opened", part: { kind } as Part, document: plan });
  }, [live, read, plan, decisions]);
}
