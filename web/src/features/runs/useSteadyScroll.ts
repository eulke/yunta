import { useCallback, useRef, useSyncExternalStore } from "react";

/** Closer than this to its end, in pixels, a person is reading the last lines of the thread. */
const AT_THE_END = 24;
/** What stays over an entry the thread goes to, in pixels: the gap that parts two entries. */
const OVER_AN_ENTRY = 14;
/** What finds each entry of the thread in its pane. */
const ENTRY = ":scope > :first-child > [data-row]";
/** What finds each thing that an agent says while the person has it on screen. */
const SAID_NOW = "[data-news] > [data-row]";
/** What finds the talk of each session at work. */
const AT_WORK = "[data-live]";
/** The room that the list keeps under its last line, for its style. */
const ROOM = "--run-room";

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
 * lacks under its last line. At the end of the pane they follow what arrives, and what they open
 * there, up to the first line of it: a card taller than the pane shows its beginning. Only their own
 * scroll takes them to the end: a browser that has no more to show also scrolls, and nobody asked
 * for that.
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
  /** Every row there was, by its name. */
  private readonly seen = new Set<string>();
  /** The ones that came since the person left the end. */
  private readonly came = new Set<string>();
  /** The line that the person pressed last, while what it opened can still be on its way. */
  private opened: Element | null = null;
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
    this.note(pane);
    const held = this.held.find(({ element }) => element.isConnected);
    if ((arrived && this.follows) || !held) this.shows = false;
    if (this.follows && !this.shows) {
      this.follow(pane, arrived);
    } else if (held) {
      const to = pane.scrollTop + this.movedBy(held);
      if (this.shows) this.goTo(pane, to);
      else this.stay(pane, to);
      if (this.shows) this.follows = this.isAtTheEnd(pane);
    }
    if (!this.shows) this.hold(pane);
    this.say(pane);
  }

  /** Goes down with what `arrived`, or with what the person opened, as far as its first line. */
  private follow(pane: HTMLElement, arrived: Element | null): void {
    if (arrived || !this.opened?.isConnected) this.opened = null;
    const first = arrived ?? this.opened;
    const start = first ? this.topOf(first, pane) - OVER_AN_ENTRY : Number.POSITIVE_INFINITY;
    // What comes in sight fills the room there is under the last line before anything moves.
    const at = this.spare > 0 && start >= pane.scrollTop ? pane.scrollTop : 0;
    this.stay(pane, Math.max(at, Math.min(start, this.endOf(pane))));
    this.follows = this.isAtTheEnd(pane);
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
    this.opened = null;
    this.follows = this.isAtTheEnd(pane);
    this.note(pane);
    this.say(pane);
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
    this.shows = false;
    this.opened = null;
    this.goTo(pane, this.endOf(pane));
    this.follows = true;
    this.note(pane);
    this.hold(pane);
    this.say(pane);
  }

  /**
   * The person presses `line`, which opens what it stands for or closes it: it stays under their
   * hand while `change` paints, and what it opened comes into sight.
   */
  fold(line: Element, opens: boolean, change: () => void): void {
    const { pane } = this;
    const held = { element: line, top: line.getBoundingClientRect().top };
    this.held = [held];
    this.follows = false;
    this.shows = false;
    change();
    if (!pane) return;
    requestAnimationFrame(() => {
      this.stay(pane, pane.scrollTop + this.movedBy(held));
      const opened = line.nextElementSibling;
      const { top, bottom } = pane.getBoundingClientRect();
      const hidden = opened ? opened.getBoundingClientRect().bottom - bottom + OVER_AN_ENTRY : 0;
      const room = line.getBoundingClientRect().top - top;
      if (hidden > 0 && room > 0) pane.scrollTop += Math.min(hidden, room);
      this.taken(pane);
      // An agent at work goes on saying things, and the person opened it to follow them.
      this.opened = opens && !opened?.querySelector(AT_WORK) ? line : null;
    });
  }

  /** The person left the pane where it is. */
  private taken(pane: HTMLElement): void {
    this.shows = false;
    this.opened = null;
    this.stay(pane, pane.scrollTop);
    this.follows = this.isAtTheEnd(pane);
    this.hold(pane);
    this.say(pane);
  }

  /** Says how much came under what the person sees, which is nothing at the end. */
  private say(pane: HTMLElement): void {
    if (this.isAtTheEnd(pane)) this.came.clear();
    const { size } = this.came;
    if (size === this.fresh) return;
    this.fresh = size;
    for (const paint of this.painters) paint();
  }

  /**
   * Takes note of the rows there are. For a person over the end, the ones nobody saw are news: each
   * entry, and what an agent says now. What it had said, and what shows in a row that they opened,
   * was there and only took its time.
   */
  private note(pane: HTMLElement): void {
    const isFirst = this.seen.size === 0;
    const rows = namesIn(pane, `${ENTRY}, ${SAID_NOW}`);
    const news = rows.filter((row) => !this.seen.has(row));
    for (const row of rows) this.seen.add(row);
    if (this.follows || isFirst) return;
    for (const row of news) this.came.add(row);
  }

  /** The first of the entries that came at the end since the last look, or `null`. */
  private arrived(pane: HTMLElement): Element | null {
    const entries = pane.querySelectorAll<HTMLElement>(ENTRY);
    const last = Array.from(entries).findLastIndex(({ dataset }) =>
      this.seen.has(dataset.row ?? ""),
    );
    return entries[last + 1] ?? null;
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
    if (this.spare > 0 && list instanceof HTMLElement) list.style.removeProperty(ROOM);
    this.spare = 0;
    return pane.scrollHeight - pane.clientHeight;
  }

  /**
   * Leaves the pane at `top`, with the room a shorter thread lacks for it. The room goes around
   * the entries: a height of the list would keep from its observer that they changed.
   */
  private stay(pane: HTMLElement, top: number): void {
    const { firstElementChild: list } = pane;
    const lacks = top - this.endOf(pane);
    if (lacks >= 1 && list instanceof HTMLElement) {
      this.spare = lacks;
      list.style.setProperty(ROOM, `${lacks}px`);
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

/** The names of the rows that `selector` finds in `of`. */
function namesIn(of: Element, selector: string): string[] {
  const rows = of.querySelectorAll<HTMLElement>(selector);
  return Array.from(rows, ({ dataset }) => dataset.row ?? "");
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
