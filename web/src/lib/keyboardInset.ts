import { useLayoutEffect } from "react";

/** Over this scale a person zoomed in, so what the visual viewport leaves out is no keyboard. */
const ZOOMED_IN = 1.01;

/**
 * Keeps in `--keyboard-inset` how much of the page's bottom the on-screen keyboard covers, for
 * what rests on it. Phones draw the keyboard over the page and leave its layout as it was, so
 * neither `dvh` nor `position: sticky` sees it.
 */
export function useKeyboardInset(): void {
  useLayoutEffect(() => {
    const viewport = window.visualViewport;
    if (!viewport) return;
    const { style } = document.documentElement;
    const follow = () => {
      const covered = window.innerHeight - viewport.offsetTop - viewport.height;
      const inset = viewport.scale > ZOOMED_IN ? 0 : Math.max(0, Math.round(covered));
      style.setProperty("--keyboard-inset", `${inset}px`);
    };
    follow();
    viewport.addEventListener("resize", follow);
    viewport.addEventListener("scroll", follow);
    return () => {
      viewport.removeEventListener("resize", follow);
      viewport.removeEventListener("scroll", follow);
      style.removeProperty("--keyboard-inset");
    };
  }, []);
}
