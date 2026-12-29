import { type RefObject, useEffect } from "react";

/** Where the keyboard is, by names that outlive the element that has the focus. */
interface Held {
  readonly element: Element;
  /** The place and the block it is in, and every block of the card in order. */
  readonly place: string | undefined;
  readonly block: string | undefined;
  readonly blocks: readonly string[];
}

/**
 * A card loses parts while somebody is on them: the link that adds something goes when the plan is
 * approved, and with it the part that says what to look at first. The browser then leaves the focus
 * at the top of the page. Here it goes to what is left of where it was, or to what is nearest, and
 * nothing scrolls.
 */
export function useKeptFocus(card: RefObject<HTMLElement | null>): void {
  useEffect(() => {
    const { current } = card;
    if (!current) return;
    let held: Held | null = null;
    const hold = ({ target }: FocusEvent) => {
      if (target instanceof Element) held = whereIs(target, current);
    };
    const leave = () =>
      // What a card loses loses the focus too, and nobody left.
      queueMicrotask(() => {
        if (held?.element.isConnected && !current.contains(document.activeElement)) held = null;
      });
    const watch = new MutationObserver(() => {
      if (!held || held.element.isConnected) return;
      const next = whatIsLeft(held, current);
      held = null;
      if (document.activeElement !== document.body) return;
      if (!next.hasAttribute("tabindex")) next.tabIndex = -1;
      next.focus({ preventScroll: true });
    });
    current.addEventListener("focusin", hold);
    current.addEventListener("focusout", leave);
    watch.observe(current, { childList: true, subtree: true });
    return () => {
      current.removeEventListener("focusin", hold);
      current.removeEventListener("focusout", leave);
      watch.disconnect();
    };
  }, [card]);
}

function whereIs(element: Element, card: HTMLElement): Held {
  return {
    element,
    place: element.closest<HTMLElement>("[data-place]")?.dataset.place,
    block: element.closest(".plan-block")?.id,
    blocks: [...card.querySelectorAll(".plan-block")].map(({ id }) => id),
  };
}

function whatIsLeft({ place, block, blocks }: Held, card: HTMLElement): HTMLElement {
  const its = block === undefined ? null : document.getElementById(block);
  const places = its?.querySelectorAll<HTMLElement>("[data-place]") ?? [];
  const same = [...places].find((one) => one.dataset.place === place);
  if (same) return same;
  const at = block === undefined ? 0 : blocks.indexOf(block);
  const nearest = [...blocks.slice(at), ...blocks.slice(0, at).reverse()];
  const left = nearest.map((id) => document.getElementById(id)).find((one) => one !== null);
  return left ?? card;
}
