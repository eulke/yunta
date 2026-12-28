import { useCallback, useRef, useSyncExternalStore } from "react";

/** Closer than this to its end, in pixels, a person is reading the last lines of the thread. */
const AT_THE_END = 24;
/** What stays over an entry the thread goes to, in pixels: the gap that parts two entries. */
const OVER_AN_ENTRY = 14;

/** What a person reads and where on the screen it stands. */
interface Held {
  readonly element: Element;
  readonly top: number;
}

/** What changes by itself inside an entry, so that the part a person reads is held and not the top. */
const PARTS = "[data-held], [data-place]";
/** What stays over the parts of an entry while they go under it. */
const COVERS = "[data-covers]";

/**
 * The scroll of a pane whose content changes while a person reads it.
 *
 * What they read stays where it is on the screen, whatever grows, shrinks or arrives around it, and
 * whatever the header and the box do. When the thread gets too short for that, it keeps the room it
 * lacks under its last line. At the end of the pane they follow what arrives, up to the first line
 * of it: a card taller than the pane shows its beginning. Only their own scroll takes them to the
 * end: a browser that has no more to show also scrolls, and nobody asked for that.
 *
 * The browser's own scroll anchoring does not hold a line when the pane itself moves, and Safari
 * has none, so it is off and this does it.
 */
class SteadyScroll {
  /** The rows that came since the person left the end. */
  fresh = 0;
  private pane: HTMLElement | null = null;
  /**
   * What the person reads: the smallest part of an entry that has parts, then what is around it, for
   * when that part goes away.
   */
  private held: readonly Held[] = [];
  private follows = false;
  /** How many rows there were when the person left the end. */
  private read = 0;
  private last: Element | null = null;
  /**
   * `held` is what the thread was taken to. It keeps the place it was given until the person
   * scrolls, because the entries around it take their real height only once they are in sight.
   */
  private shows = false;
  /** Where the pane was last seen, which tells the scrolls of the person from every other one. */
  private put = 0;
  /** The room kept under the last line, in pixels. */
  private spare = 0;
  private readonly painters = new Set<() => void>();

  readonly subscribe = (paint: () => void): (() => void) => {
    this.painters.add(paint);
    return () => this.painters.delete(paint);
  };

  /** Whether the person reads over the end, so that nothing they see may change by itself. */
  get isHeld(): boolean {
    return !this.follows;
  }

  /** Holds the content of `pane`, whose first child has the entries, until what it returns is called. */
  attach(pane: HTMLElement): () => void {
    this.pane = pane;
    const scrolled = () => {
      if (Math.abs(pane.scrollTop - this.put) >= 1) this.taken(pane);
    };
    pane.addEventListener("scroll", scrolled, { passive: true });
    const sizes = new ResizeObserver(() => this.settle());
    sizes.observe(pane);
    if (pane.firstElementChild) sizes.observe(pane.firstElementChild);
    return () => {
      pane.removeEventListener("scroll", scrolled);
      sizes.disconnect();
      this.pane = null;
    };
  }

  /** After anything on screen changed: puts back what the person reads. */
  settle(): void {
    const { pane } = this;
    if (!pane) return;
    const arrived = this.arrived(pane);
    const held = this.held.find(({ element }) => element.isConnected);
    if ((arrived && this.follows) || !held) this.shows = false;
    if (this.follows && !this.shows) {
      const start = arrived ? this.topOf(arrived, pane) - OVER_AN_ENTRY : Number.POSITIVE_INFINITY;
      // What comes fills the room there is under the last line before anything moves.
      const at = this.spare > 0 ? pane.scrollTop : 0;
      this.stay(pane, Math.max(at, Math.min(start, this.endOf(pane))));
      if (!this.isAtTheEnd(pane)) this.leaveTheEnd(pane);
    } else if (held) {
      const to = pane.scrollTop + this.movedBy(held);
      if (this.shows) this.goTo(pane, to);
      else this.stay(pane, to);
      if (this.shows) this.setFollows(pane, this.isAtTheEnd(pane));
      if (!this.follows) this.count(pane);
    }
    if (!this.shows) this.hold(pane);
  }

  /** Goes to `element`, an entry or a part of one with `covered` pixels over it, and holds it. */
  show(element: Element, covered = 0): void {
    const { pane } = this;
    if (!pane) return;
    const over = covered + OVER_AN_ENTRY;
    this.endOf(pane);
    this.goTo(pane, this.topOf(element, pane) - over);
    this.showing(pane, { element, top: pane.getBoundingClientRect().top + over });
  }

  private showing(pane: HTMLElement, held: Held): void {
    this.held = [held];
    this.shows = true;
    this.last = this.lastEntry(pane);
    this.setFollows(pane, this.isAtTheEnd(pane));
  }

  /** What the person has in sight, for `putBack`: something that has a name on the page. */
  get inSight(): Held | null {
    const element = this.held.find((held) => held.element.id)?.element;
    return element ? { element, top: element.getBoundingClientRect().top } : null;
  }

  /** Puts `element` at `top` of the screen, where a person left it, and holds it. */
  putBack(element: Element, top: number): void {
    const { pane } = this;
    if (!pane) return;
    this.stay(pane, pane.scrollTop + this.movedBy({ element, top }));
    this.showing(pane, { element, top });
  }

  /** Goes to the last line and follows what comes after it. */
  toTheEnd(): void {
    const { pane } = this;
    if (!pane) return;
    this.last = this.lastEntry(pane);
    this.shows = false;
    this.goTo(pane, this.endOf(pane));
    this.setFollows(pane, true);
    this.hold(pane);
  }

  /**
   * The person opens or closes `row`: it stays under their hand while `change` paints, and what it
   * opened comes into sight.
   */
  fold(row: Element, change: () => void): void {
    const { pane } = this;
    const held = { element: row, top: row.getBoundingClientRect().top };
    this.held = [held];
    if (pane) this.setFollows(pane, false);
    this.shows = false;
    const { fresh } = this;
    change();
    if (!pane) return;
    requestAnimationFrame(() => {
      this.stay(pane, pane.scrollTop + this.movedBy(held));
      const opened = row.nextElementSibling?.getBoundingClientRect();
      const { top, bottom } = pane.getBoundingClientRect();
      const hidden = opened ? opened.bottom - bottom + OVER_AN_ENTRY : 0;
      const room = row.getBoundingClientRect().top - top;
      if (hidden > 0 && room > 0) pane.scrollTop += Math.min(hidden, room);
      // What the row shows did not come: it was there to open.
      this.read = this.rows(pane) - fresh;
      this.taken(pane);
      if (!this.follows) this.count(pane);
    });
  }

  /** The person left the pane where it is. */
  private taken(pane: HTMLElement): void {
    this.shows = false;
    this.stay(pane, pane.scrollTop);
    this.setFollows(pane, this.isAtTheEnd(pane));
    this.hold(pane);
  }

  private setFollows(pane: HTMLElement, follows: boolean): void {
    if (this.follows && !follows) this.leaveTheEnd(pane);
    this.follows = follows;
    if (follows) this.say(0);
  }

  private leaveTheEnd(pane: HTMLElement): void {
    this.follows = false;
    this.read = this.rows(pane);
  }

  private count(pane: HTMLElement): void {
    this.say(Math.max(0, this.rows(pane) - this.read));
  }

  private say(fresh: number): void {
    if (fresh === this.fresh) return;
    this.fresh = fresh;
    for (const paint of this.painters) paint();
  }

  private rows(pane: HTMLElement): number {
    return pane.querySelectorAll("[data-row]").length;
  }

  /** The first entry after the last one there was, or `null` when none came. */
  private arrived(pane: HTMLElement): Element | null {
    const before = this.last;
    this.last = this.lastEntry(pane);
    if (!before?.isConnected || before === this.last) return null;
    return before.nextElementSibling;
  }

  private lastEntry(pane: HTMLElement): Element | null {
    return pane.firstElementChild?.lastElementChild ?? null;
  }

  private topOf(entry: Element, pane: HTMLElement): number {
    return entry.getBoundingClientRect().top - pane.getBoundingClientRect().top + pane.scrollTop;
  }

  private movedBy({ element, top }: Held): number {
    return element.getBoundingClientRect().top - top;
  }

  /** The scroll that shows the last line at the bottom of the pane, with no room kept under it. */
  private endOf(pane: HTMLElement): number {
    const { firstElementChild: list } = pane;
    if (this.spare > 0 && list instanceof HTMLElement) list.style.minHeight = "";
    this.spare = 0;
    return pane.scrollHeight - pane.clientHeight;
  }

  /** Leaves the pane at `top`, with the room a shorter thread lacks for it. */
  private stay(pane: HTMLElement, top: number): void {
    const { firstElementChild: list } = pane;
    const lacks = top - this.endOf(pane);
    if (lacks >= 1 && list instanceof HTMLElement) {
      this.spare = lacks;
      list.style.minHeight = `${top + pane.clientHeight}px`;
    }
    this.goTo(pane, top);
  }

  private goTo(pane: HTMLElement, top: number): void {
    if (Math.abs(pane.scrollTop - top) >= 1) pane.scrollTop = top;
    this.put = pane.scrollTop;
  }

  private isAtTheEnd(pane: HTMLElement): boolean {
    return pane.scrollHeight - pane.scrollTop - pane.clientHeight < AT_THE_END;
  }

  /** Remembers the first entry in sight, or the first part of it, and where it stands. */
  private hold(pane: HTMLElement): void {
    const { top } = pane.getBoundingClientRect();
    const entries = pane.firstElementChild?.children ?? [];
    let from = 0;
    let to = entries.length;
    // The entries go down the pane, so the first one in sight is found by halves.
    while (from < to) {
      const middle = (from + to) >> 1;
      const bottom = entries[middle]?.getBoundingClientRect().bottom ?? 0;
      if (bottom > top) to = middle;
      else from = middle + 1;
    }
    const entry = entries[from];
    if (!entry) {
      this.held = [];
      return;
    }
    const around = [entry];
    // An entry that starts in sight is held by its top.
    if (entry.getBoundingClientRect().top < top) around.unshift(...partsRead(entry, top));
    this.held = around.map((element) => ({ element, top: element.getBoundingClientRect().top }));
  }
}

/** The first part of `entry` under `top`, or under what covers its parts: the innermost first. */
function partsRead(entry: Element, top: number): readonly Element[] {
  const line = entry.querySelector(COVERS)?.getBoundingClientRect().bottom ?? top;
  const read: Element[] = [];
  for (const part of entry.querySelectorAll(PARTS)) {
    if (read[0] && !read[0].contains(part)) break;
    if (part.getBoundingClientRect().bottom > line) read.unshift(part);
  }
  return read;
}

export function useSteadyScroll(): SteadyScroll {
  const held = useRef<SteadyScroll>(null);
  held.current ??= new SteadyScroll();
  return held.current;
}

export function useFresh(scroll: SteadyScroll): number {
  return useSyncExternalStore(
    scroll.subscribe,
    useCallback(() => scroll.fresh, [scroll]),
  );
}

export type { SteadyScroll };
