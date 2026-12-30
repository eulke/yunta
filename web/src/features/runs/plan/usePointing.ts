import { type RefObject, useContext, useEffect } from "react";
import { isShown } from "../../../lib/ui-helpers";
import { isOf } from "../evidence/evidence";
import { ShownEvidence } from "../runScreen";
import { useCardOnScreen } from "./card";

const LIT = "data-lit";
/** A place whose acts show with no pointer over it: a finger touched it, or it has selected words. */
const CHOSEN = "data-chosen";

/**
 * Pointing at a step, or at anything that names it, lights it in the whole card: in the drawing, in
 * the steps, in the risks and in the choices. The one open beside the card stays lit.
 */
export function useLitSteps(card: RefObject<HTMLElement | null>): void {
  const shown = useContext(ShownEvidence);
  const { document: plan } = useCardOnScreen();
  const open = shown?.kind === "step" && isOf(shown, plan) ? shown.step : null;
  useEffect(() => {
    const { current } = card;
    if (!current) return;
    let lit = "";
    const light = (steps: string) => {
      if (steps === lit) return;
      lit = steps;
      const these = new Set(steps.split(" ").filter(Boolean));
      for (const element of current.querySelectorAll<HTMLElement>("[data-steps]")) {
        const its = element.dataset.steps?.split(" ") ?? [];
        element.toggleAttribute(
          LIT,
          its.some((step) => these.has(step)),
        );
      }
    };
    const rest = () => light(open ?? "");
    const point = ({ target }: Event) => {
      const at = target instanceof Element ? target.closest<HTMLElement>("[data-steps]") : null;
      light(at?.dataset.steps ?? open ?? "");
    };
    rest();
    current.addEventListener("pointerover", point);
    current.addEventListener("focusin", point);
    current.addEventListener("pointerleave", rest);
    current.addEventListener("focusout", rest);
    return () => {
      light("");
      current.removeEventListener("pointerover", point);
      current.removeEventListener("focusin", point);
      current.removeEventListener("pointerleave", rest);
      current.removeEventListener("focusout", rest);
    };
  }, [card, open]);
}

/**
 * The acts of a place show under a pointer that hovers. Where a finger points they show at the place
 * it touched, and anywhere at the one whose words are selected. A press on an option of a choice is
 * a press on its button.
 */
export function usePlacesAtHand(card: RefObject<HTMLElement | null>): void {
  useEffect(() => {
    const { current } = card;
    if (!current) return;
    const choose = (place: Element | null) => {
      for (const one of current.querySelectorAll(`[${CHOSEN}]`)) {
        if (one !== place) one.removeAttribute(CHOSEN);
      }
      place?.setAttribute(CHOSEN, "");
    };
    const hasWords = () => !(document.getSelection()?.isCollapsed ?? true);
    const press = ({ target }: MouseEvent) => {
      if (!(target instanceof Element) || target.closest("button, a, summary") || hasWords())
        return;
      const option = target.closest("[data-option]")?.querySelector("button");
      if (option) {
        option.click();
        return;
      }
      const place = target.closest("[data-place]");
      choose(place?.hasAttribute(CHOSEN) ? null : place);
    };
    const select = () => {
      if (!hasWords() || !isShown(current)) return;
      const at = document.getSelection()?.anchorNode;
      if (at && current.contains(at)) choose(at.parentElement?.closest("[data-place]") ?? null);
    };
    current.addEventListener("click", press);
    document.addEventListener("selectionchange", select);
    return () => {
      current.removeEventListener("click", press);
      document.removeEventListener("selectionchange", select);
    };
  }, [card]);
}
