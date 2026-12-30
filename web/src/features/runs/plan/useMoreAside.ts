import { type RefObject, useLayoutEffect } from "react";

/**
 * Marks a box that scrolls sideways with the sides it has more on, `data-before` and `data-after`,
 * where its edge fades out. `holds` names what is in it: other things take another room.
 */
export function useMoreAside(box: RefObject<HTMLElement | null>, holds: string): void {
  // biome-ignore lint/correctness/useExhaustiveDependencies: what it holds changes how wide it is
  useLayoutEffect(() => {
    const element = box.current;
    if (!element) return;
    const tell = () => {
      const { scrollLeft, clientWidth, scrollWidth } = element;
      element.toggleAttribute("data-before", scrollLeft > 0);
      element.toggleAttribute("data-after", scrollLeft + clientWidth < scrollWidth - 1);
    };
    tell();
    element.addEventListener("scroll", tell, { passive: true });
    const size = new ResizeObserver(tell);
    size.observe(element);
    return () => {
      element.removeEventListener("scroll", tell);
      size.disconnect();
    };
  }, [box, holds]);
}
