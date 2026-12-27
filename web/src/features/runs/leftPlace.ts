import type { RouterHistory } from "@tanstack/react-router";
import type { SteadyScroll } from "./useSteadyScroll";

/** An element of the page, by its id, and how far under the top of the screen it stood, in pixels. */
interface Stood {
  readonly id: string;
  readonly top: number;
}

/** Where a person was in the window of a run as a link in it took them elsewhere. */
export interface LeftPlace {
  /** The entry of the history they left from, which the way back leads to. */
  readonly entry: string;
  /** What they had opened or closed. */
  readonly rows: ReadonlyMap<string, boolean>;
  /** What holds the link they took. */
  readonly link: Stood;
  /** What they had in sight of the thread. */
  readonly thread: Stood | null;
}

export function entryOf(history: RouterHistory): string | undefined {
  return history.location.state.__TSR_key;
}

/** The place of a person who takes the link that the element `id` holds. */
export function placeAt(
  id: string,
  scroll: SteadyScroll,
  rows: ReadonlyMap<string, boolean>,
  history: RouterHistory,
): LeftPlace | null {
  const entry = entryOf(history);
  const link = linkIn(id);
  if (entry === undefined || !link) return null;
  const { inSight } = scroll;
  return {
    entry,
    rows,
    link: { id, top: link.getBoundingClientRect().top },
    thread: inSight?.element.id ? { id: inSight.element.id, top: inSight.top } : null,
  };
}

/** Puts the page as it was at `place`, on the link that was taken. */
export function comeBackTo({ link: { id, top }, thread }: LeftPlace, scroll: SteadyScroll): void {
  const link = linkIn(id);
  const evidence = link?.closest(".run-side-body");
  const inThread = thread && document.getElementById(thread.id);
  if (evidence && link) evidence.scrollTop += link.getBoundingClientRect().top - top;
  if (link && !evidence) scroll.putBack(link, top);
  else if (inThread) scroll.putBack(inThread, thread.top);
  link?.focus({ preventScroll: true });
  // The screen can be a smaller one by now.
  link?.scrollIntoView({ block: "nearest" });
}

function linkIn(id: string): HTMLElement | null {
  return document.getElementById(id)?.querySelector("a") ?? null;
}
