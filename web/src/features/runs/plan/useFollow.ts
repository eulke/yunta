import { useCallback } from "react";
import type { PlanEvidence, PlanTarget } from "../../../protocol/generated";
import type { Evidence } from "../evidence/evidence";
import { useRunScreen } from "../runScreen";
import { useCardOnScreen } from "./card";

/** What the pane beside the thread shows for what a card names. */
function evidenceOf(evidence: PlanEvidence, document: string): Evidence {
  switch (evidence.kind) {
    case "step":
      return { kind: "step", document, step: evidence.step };
    case "change":
      return { kind: "file", path: evidence.path };
    case "proofs":
    case "touches":
    case "cost":
    case "sources":
      return { kind: evidence.kind, document };
  }
}

/** Takes the reader where a link of the card leads, or leaves its note in the box. */
export function useFollow(): (to: PlanTarget) => void {
  const { live, open, goToPart } = useRunScreen();
  const { entry, document } = useCardOnScreen();
  return useCallback(
    (to: PlanTarget) => {
      switch (to.kind) {
        case "block":
          goToPart(entry, to.block, to.place ?? null);
          break;
        case "evidence":
          open(evidenceOf(to.evidence, document));
          break;
        case "note": {
          const { part, passage } = to.place;
          const place = {
            part,
            passage: passage ?? null,
            document,
            removed: false,
            words: "",
          };
          live.act({ kind: "note", place, text: to.text });
        }
      }
    },
    [live, open, goToPart, entry, document],
  );
}
