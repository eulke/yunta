/** What ends a press: its own end, or a menu or another window that takes it before. */
const PRESS_ENDS = ["pointerup", "pointercancel", "contextmenu", "blur"];

/** A screen that can hold back what the daemon answers. */
interface HoldsAnswers {
  keepAnswersBack(): void;
  letAnswersLand(): void;
}

/**
 * Holds the screen still from the press of a pointer until after its click. An answer that paints
 * in between moves what is under the finger, and the browser gives the click to nobody.
 */
export function settleAfterPress(screen: HoldsAnswers): void {
  screen.keepAnswersBack();
  const done = new AbortController();
  const release = () => {
    done.abort();
    setTimeout(() => screen.letAnswersLand(), 0);
  };
  for (const end of PRESS_ENDS) window.addEventListener(end, release, { signal: done.signal });
}
